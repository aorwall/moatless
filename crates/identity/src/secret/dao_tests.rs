//! The secret DAO against Postgres: a write leaves a network secret's
//! `allowed_hosts`, `allowed_methods` and `allowed_paths` as they are, and
//! `mark_used` is throttled.

use sqlx::PgPool;

use super::{PgSecretDao, SecretDao, SecretInsert, SecretReplace};
use moatless_types::access_control::ScopeContext;

fn insert<'a>(id: &'a str, kind: &'a str) -> SecretInsert<'a> {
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
        actor_id: "admin",
    }
}

#[sqlx::test]
async fn an_insert_has_no_binding_and_a_replace_keeps_one(pool: PgPool) {
    let dao = PgSecretDao(pool.clone());
    let inserted = dao.insert(insert("s1", "env")).await.unwrap();
    assert!(inserted.allowed_hosts.is_empty() && !inserted.is_network());

    sqlx::query(
        "UPDATE secrets SET allowed_hosts = '{api.linear.app}', allowed_paths = '{/v1}' \
         WHERE id = 's1'",
    )
    .execute(&pool)
    .await
    .unwrap();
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
                enabled: Some(false),
                actor_id: "admin",
            },
            &ctx,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replaced.allowed_hosts, ["api.linear.app"]);
    assert_eq!(replaced.allowed_paths, ["/v1"]);
    assert!(!replaced.enabled);
}

#[sqlx::test]
async fn mark_used_stamps_at_most_once_a_minute(pool: PgPool) {
    let dao = PgSecretDao(pool.clone());
    dao.insert(insert("s1", "env")).await.unwrap();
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
