//! `secrets.allowed_hosts` against Postgres: the column round-trips through the
//! DAO, and the CHECK keeps hosts off kinds that never reach a request header.

use sqlx::PgPool;

use super::{PgSecretDao, SecretDao, SecretInsert, SecretReplace};
use moatless_types::access_control::ScopeContext;

fn insert<'a>(id: &'a str, kind: &'a str, hosts: &'a [String]) -> SecretInsert<'a> {
    SecretInsert {
        id,
        scope: "global",
        owner_user_id: None,
        key: "LINEAR_API_KEY",
        kind,
        provider: None,
        value_ciphertext: None,
        encryption_nonce: None,
        encrypted_data_key: None,
        external_ref: Some("ref"),
        kms_key_id: None,
        encryption_version: 1,
        allowed_hosts: hosts,
        actor_id: "admin",
    }
}

#[sqlx::test]
async fn allowed_hosts_round_trip_through_insert_and_replace(pool: PgPool) {
    let dao = PgSecretDao(pool);
    let hosts = vec!["api.linear.app".to_string()];

    let inserted = dao.insert(insert("s1", "env", &hosts)).await.unwrap();
    assert_eq!(inserted.allowed_hosts, hosts);

    #[expect(clippy::disallowed_methods, reason = "a test acting as the system")]
    let ctx = ScopeContext::system();
    let replaced = dao
        .replace(
            SecretReplace {
                id: "s1",
                kind: "env",
                provider: None,
                value_ciphertext: None,
                encryption_nonce: None,
                encrypted_data_key: None,
                external_ref: Some("ref"),
                kms_key_id: None,
                encryption_version: 1,
                enabled: None,
                allowed_hosts: &[],
                actor_id: "admin",
            },
            &ctx,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(replaced.allowed_hosts.is_empty());
}

#[sqlx::test]
async fn hosts_on_a_provider_token_are_refused(pool: PgPool) {
    let dao = PgSecretDao(pool);
    let hosts = vec!["api.github.com".to_string()];

    let err = dao
        .insert(insert("s1", "provider_token", &hosts))
        .await
        .unwrap_err();

    let constraint = err
        .as_database_error()
        .and_then(|e| e.constraint())
        .map(str::to_string);
    assert_eq!(
        constraint.as_deref(),
        Some("secrets_allowed_hosts_kind_chk")
    );
}
