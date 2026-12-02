use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;

use super::{ForgejoAccess, ForgejoProviderTokenStatus};
use crate::auth::provider_token_dao::{PgProviderTokenDao, ProviderTokenDao};
use crate::auth::provider_tokens::{
    AUTH_METHOD_SECRET_REF, SECRET_REF_TOKEN_PLACEHOLDER, forgejo_provider_key,
};
use crate::forgejo::dao::{ForgejoInstanceRecord, PgForgejoInstanceDao};
use crate::forgejo::instances::ForgejoInstances;
use crate::secret::models::EncryptedSecretValue;
use crate::secret::test_support::service_with;
use moatless_types::http::HttpTimeouts;

async fn store_pat(tokens: &PgProviderTokenDao, user_id: &str, provider: &str) {
    tokens
        .upsert_token_with_auth_method(
            user_id,
            provider,
            AUTH_METHOD_SECRET_REF,
            SECRET_REF_TOKEN_PLACEHOLDER,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
}

fn status(host: &str, auth_method: Option<&str>) -> ForgejoProviderTokenStatus {
    ForgejoProviderTokenStatus {
        host: host.to_string(),
        connected: auth_method.is_some(),
        auth_method: auth_method.map(str::to_string),
        has_pat_override: false,
        // No cipher is configured, so no registration is usable.
        oauth_available: false,
    }
}

/// A host the caller reached with a personal access token alone has no
/// registered instance, and is listed beside the registered ones.
#[sqlx::test]
async fn a_host_reached_only_by_a_token_is_listed(pool: PgPool) {
    PgForgejoInstanceDao(pool.clone())
        .upsert(
            &ForgejoInstanceRecord {
                id: "fi-1".into(),
                host: "registered.example.com".into(),
                client_id: "client".into(),
                client_secret: EncryptedSecretValue {
                    value_ciphertext: vec![1],
                    encryption_nonce: vec![2],
                    encrypted_data_key: vec![3],
                    kms_key_id: "kms".into(),
                    encryption_version: 1,
                },
                ca_bundle_pem: None,
            },
            false,
            "admin",
        )
        .await
        .unwrap();
    let tokens = PgProviderTokenDao(pool.clone());
    store_pat(
        &tokens,
        "user-1",
        &forgejo_provider_key("git.example.com:3000"),
    )
    .await;
    store_pat(
        &tokens,
        "user-2",
        &forgejo_provider_key("other.example.com"),
    )
    .await;
    store_pat(&tokens, "user-1", "github").await;

    let access = ForgejoAccess::new(
        Arc::new(tokens),
        Arc::new(service_with(Vec::new())),
        Arc::new(ForgejoInstances::new(PgForgejoInstanceDao(pool), None)),
        HttpTimeouts {
            connect: Duration::from_secs(1),
            total: Duration::from_secs(1),
        },
    );

    assert_eq!(
        access.connections("user-1").await.unwrap(),
        vec![
            status("git.example.com:3000", Some(AUTH_METHOD_SECRET_REF)),
            status("registered.example.com", None),
        ]
    );
}

/// A re-registration that keeps the bundle leaves it stored, and one that
/// sends none clears it.
#[sqlx::test]
async fn a_re_registration_keeps_or_clears_the_ca_bundle(pool: PgPool) {
    let dao = PgForgejoInstanceDao(pool);
    let record = |ca_bundle_pem: Option<&str>| ForgejoInstanceRecord {
        id: "fi-1".into(),
        host: "ca.example.com".into(),
        client_id: "client".into(),
        client_secret: EncryptedSecretValue {
            value_ciphertext: vec![1],
            encryption_nonce: vec![2],
            encrypted_data_key: vec![3],
            kms_key_id: "kms".into(),
            encryption_version: 1,
        },
        ca_bundle_pem: ca_bundle_pem.map(str::to_string),
    };
    let (_, stored) = dao
        .upsert(&record(Some("pem")), false, "admin")
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("pem"));
    let (_, kept) = dao.upsert(&record(None), true, "admin").await.unwrap();
    assert_eq!(kept.as_deref(), Some("pem"));
    assert_eq!(
        dao.ca_bundle("ca.example.com").await.unwrap().as_deref(),
        Some("pem")
    );
    let (_, cleared) = dao.upsert(&record(None), false, "admin").await.unwrap();
    assert_eq!(cleared, None);
}
