//! `secrets.allowed_hosts`, `allowed_methods` and `allowed_paths` against
//! Postgres: the columns round-trip through the DAO, and the CHECKs keep hosts
//! off kinds that never reach a request header and methods and paths off a
//! secret with no hosts.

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
        allowed_methods: &[],
        allowed_paths: &[],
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
                allowed_methods: &[],
                allowed_paths: &[],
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

#[sqlx::test]
async fn methods_and_paths_round_trip_and_need_hosts(pool: PgPool) {
    let dao = PgSecretDao(pool);
    let hosts = vec!["api.linear.app".to_string()];
    let methods = vec!["POST".to_string()];
    let paths = vec!["/graphql".to_string()];

    let inserted = dao
        .insert(SecretInsert {
            allowed_methods: &methods,
            allowed_paths: &paths,
            ..insert("s1", "env", &hosts)
        })
        .await
        .unwrap();
    assert_eq!(inserted.allowed_methods, methods);
    assert_eq!(inserted.allowed_paths, paths);

    let err = dao
        .insert(SecretInsert {
            allowed_paths: &paths,
            ..insert("s2", "env", &[])
        })
        .await
        .unwrap_err();
    let constraint = err
        .as_database_error()
        .and_then(|e| e.constraint())
        .map(str::to_string);
    assert_eq!(
        constraint.as_deref(),
        Some("secrets_allowed_methods_paths_hosts_chk")
    );
}

#[sqlx::test]
async fn mark_used_stamps_at_most_once_a_minute(pool: PgPool) {
    let dao = PgSecretDao(pool.clone());
    dao.insert(insert("s1", "env", &[])).await.unwrap();
    let last_used = || async {
        sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT last_used_at FROM secrets WHERE id = 's1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };

    dao.mark_used("s1").await.unwrap();
    let first = last_used().await.expect("a never-used secret is stamped");

    dao.mark_used("s1").await.unwrap();
    assert_eq!(
        last_used().await,
        Some(first),
        "a stamp within the minute stays"
    );

    sqlx::query("UPDATE secrets SET last_used_at = now() - interval '2 minutes' WHERE id = 's1'")
        .execute(&pool)
        .await
        .unwrap();
    let stale = last_used().await.unwrap();
    dao.mark_used("s1").await.unwrap();
    assert!(
        last_used().await.unwrap() > stale,
        "a stale stamp is renewed"
    );
}
