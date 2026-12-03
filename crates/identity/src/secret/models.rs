//! Secret domain types and validation helpers.

use chrono::{DateTime, Utc};
use moatless_types::secret::SecretSource;

/// Persisted secret row. The plaintext value is intentionally absent.
#[derive(sqlx::FromRow, Debug, Clone)]
pub struct SecretRecord {
    pub id: String,
    pub scope: String,
    pub owner_user_id: Option<String>,
    pub key: String,
    pub kind: String,
    pub provider: Option<String>,
    pub value_ciphertext: Option<Vec<u8>>,
    pub encryption_nonce: Option<Vec<u8>>,
    pub encrypted_data_key: Option<Vec<u8>>,
    pub external_ref: Option<String>,
    pub kms_key_id: Option<String>,
    pub encryption_version: i32,
    pub created_by: String,
    pub updated_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub version: i32,
    pub enabled: bool,
    /// Hosts the zone gateway may send the value to. Non-empty makes this a
    /// network secret, whose value never reaches a pod.
    pub allowed_hosts: Vec<String>,
    /// Methods the value is sent with; empty is any.
    pub allowed_methods: Vec<String>,
    /// Path prefixes the value is sent to; empty is any.
    pub allowed_paths: Vec<String>,
}

impl SecretRecord {
    pub fn is_network(&self) -> bool {
        !self.allowed_hosts.is_empty()
    }

    pub fn source(&self) -> SecretSource {
        if self.external_ref.is_some() {
            SecretSource::ExternalRef
        } else {
            SecretSource::InlineEncrypted
        }
    }
}

/// Storage payload for an encrypted inline secret.
#[derive(Debug, Clone)]
pub struct EncryptedSecretValue {
    pub value_ciphertext: Vec<u8>,
    pub encryption_nonce: Vec<u8>,
    pub encrypted_data_key: Vec<u8>,
    pub kms_key_id: String,
    pub encryption_version: i32,
}
