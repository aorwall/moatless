//! `ensure` against a real database: what a pre-created account looks like
//! to the sign-in that later finds it.

use sqlx::PgPool;

use super::ensure;
use crate::auth::github::registry::GitHubAppRegistry;
use crate::auth::oidc_dao::find_identity;
use crate::auth::users_dao::{PgUserDao, UserDao};
use moatless_types::auth::{AuthConfig, AuthProvider, OidcConfig};

const ISSUER: &str = "https://id.example.com/";

fn oidc_auth(users: &str) -> AuthConfig {
    let mut auth = moatless_core::config::Config::test_minimal().auth;
    auth.provider = AuthProvider::Oidc;
    auth.oidc = Some(OidcConfig {
        provider_id: "corp".into(),
        name: "Corp".into(),
        issuer: ISSUER.into(),
        client_id: "id".into(),
        client_secret: "secret".into(),
        callback_url: "https://moatless.example.com/cb".into(),
        auto_provision: false,
        auto_link_verified_email: false,
        allowed_domains: vec![],
    });
    auth.declared_users = serde_json::from_str(users).unwrap();
    auth
}

fn no_apps() -> GitHubAppRegistry {
    GitHubAppRegistry::new(
        None,
        None,
        None,
        moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
        moatless_core::config::HttpConfig::default().github,
    )
}

#[sqlx::test]
async fn a_declared_oidc_user_with_an_email_exists_before_signing_in_and_once(pool: PgPool) {
    let auth = oidc_auth(r#"[{"identity":"corp|sub-1","email":"Ada@Example.com","login":"ada"}]"#);
    let users = PgUserDao(pool.clone());

    ensure(&pool, &users, &auth, &no_apps()).await;
    ensure(&pool, &users, &auth, &no_apps()).await;

    let (id, is_bot) = find_identity(&pool, ISSUER, "sub-1")
        .await
        .unwrap()
        .expect("the sign-in that presents corp|sub-1 finds the account");
    assert!(!is_bot);
    let user = users.get_user(&id).await.unwrap().unwrap();
    assert_eq!(user.login, "ada");
    assert_eq!(user.email.as_deref(), Some("ada@example.com"));
    assert_eq!(users.sign_in_keys(&id).await.unwrap(), ["corp|sub-1"]);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "a second ensure creates nothing");
}

#[sqlx::test]
async fn a_declared_user_without_an_email_waits_for_their_first_sign_in(pool: PgPool) {
    let mut auth = oidc_auth(r#"[{"identity":"github|42"}]"#);
    auth.provider = AuthProvider::GitHubApp;
    let users = PgUserDao(pool.clone());

    ensure(&pool, &users, &auth, &no_apps()).await;

    assert!(
        users
            .find_user_by_sign_in_key("github", "42")
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test]
async fn a_declared_github_user_with_an_email_is_found_by_its_sign_in_key(pool: PgPool) {
    let mut auth = oidc_auth(r#"[{"identity":"github|42","email":"gh@example.com"}]"#);
    auth.provider = AuthProvider::GitHubApp;
    let users = PgUserDao(pool.clone());

    ensure(&pool, &users, &auth, &no_apps()).await;

    let user = users
        .find_user_by_sign_in_key("github", "42")
        .await
        .unwrap()
        .expect("the GitHub sign-in finds the pre-created account");
    assert_eq!(user.login, "gh");
    assert!(
        find_identity(&pool, ISSUER, "42").await.unwrap().is_none(),
        "only an OIDC entry gets an oidc_identities row"
    );
}
