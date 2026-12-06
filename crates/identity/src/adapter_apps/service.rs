//! Adapter app validation and encryption operations.

use super::models::{AdapterAppInput, SealedAdapterApp, StoredAdapterApp};
use crate::{
    auth::error::AuthError,
    secret::service::{LocalEnvelopeSecretCipher, SecretCipher},
};
use moatless_core::db::DbPool;
use moatless_types::secret::SecretsConfig;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) fn secret_fingerprint(plaintext: &str) -> String {
    let digest = Sha256::digest(plaintext.trim().as_bytes());
    hex::encode(&digest[..8])
}

fn secret_aad(app_id: &str) -> &str {
    app_id
}

pub fn app_id(adapter_kind: &str, app_key: &str) -> String {
    format!("aa_{adapter_kind}_{app_key}")
}

pub fn require_cipher(
    secrets: &SecretsConfig,
) -> Result<std::sync::Arc<dyn SecretCipher>, AuthError> {
    LocalEnvelopeSecretCipher::from_config(secrets).ok_or_else(|| {
        AuthError::Config(
            "DB-backed Adapter app config requires SECRETS_ENCRYPTION_KEY to store secrets"
                .to_string(),
        )
    })
}

fn validate_adapter_app(input: &AdapterAppInput) -> Result<(), AuthError> {
    let valid_kind = !input.adapter_kind.is_empty()
        && input.adapter_kind.len() <= 32
        && input
            .adapter_kind
            .starts_with(|c: char| c.is_ascii_lowercase())
        && input
            .adapter_kind
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid_kind {
        return Err(AuthError::BadRequest(format!(
            "'{}' is not a usable Adapter kind",
            input.adapter_kind
        )));
    }
    let valid_key = !input.app_key.is_empty()
        && input.app_key.len() <= 64
        && input
            .app_key
            .starts_with(|c: char| c.is_ascii_alphanumeric())
        && input
            .app_key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid_key {
        return Err(AuthError::BadRequest(format!(
            "'{}' is not a usable Adapter app key",
            input.app_key
        )));
    }
    Ok(())
}

pub async fn upsert_adapter_app(
    db: &DbPool,
    secrets: &SecretsConfig,
    input: AdapterAppInput,
    actor_id: &str,
) -> Result<StoredAdapterApp, AuthError> {
    let cipher = require_cipher(secrets)?;
    upsert_adapter_app_with_cipher(db, cipher.as_ref(), input, actor_id).await
}

pub(crate) async fn upsert_adapter_app_with_cipher(
    db: &DbPool,
    cipher: &dyn SecretCipher,
    input: AdapterAppInput,
    actor_id: &str,
) -> Result<StoredAdapterApp, AuthError> {
    let input = seal(input, cipher)?;
    super::app_dao::upsert(db, input, actor_id).await
}

fn seal(input: AdapterAppInput, cipher: &dyn SecretCipher) -> Result<SealedAdapterApp, AuthError> {
    validate_adapter_app(&input)?;
    let id = app_id(input.adapter_kind, &input.app_key);
    let fingerprints = input
        .secrets
        .iter()
        .map(|secret| {
            (
                secret.name.to_string(),
                Value::String(secret_fingerprint(&secret.plaintext)),
            )
        })
        .collect();
    let secrets = input
        .secrets
        .into_iter()
        .map(|secret| {
            let value = cipher
                .encrypt(secret_aad(&id), &secret.plaintext)
                .map_err(|e| {
                    AuthError::Config(format!("Failed to encrypt Adapter app secret: {e}"))
                })?;
            Ok((secret.name, value))
        })
        .collect::<Result<_, AuthError>>()?;
    Ok(SealedAdapterApp {
        adapter_kind: input.adapter_kind,
        app_key: input.app_key,
        display_name: input.display_name,
        config_json: input.config_json,
        fingerprints,
        secrets,
    })
}

/// Validate and seal an app before handing it to persistence.
pub(crate) async fn save_adapter_app(
    dao: &dyn super::dao::AdapterAppDao,
    cipher: &dyn SecretCipher,
    input: AdapterAppInput,
    actor_id: &str,
) -> Result<StoredAdapterApp, AuthError> {
    dao.upsert_adapter_app(seal(input, cipher)?, actor_id).await
}

/// Every stored app, as `(adapter_kind, app_key)`.
pub async fn stored_app_keys(db: &DbPool) -> Result<Vec<(String, String)>, AuthError> {
    super::app_dao::stored_keys(db).await
}
