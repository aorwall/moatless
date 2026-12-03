use async_trait::async_trait;
use moatless_types::access_control::ScopeContext;
use moatless_types::store::StoreError;
use std::collections::HashMap;

/// One secret's value and the requests it is bound to.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue {
    pub value: String,
    /// Non-empty for a network secret, whose value only the zone gateway and
    /// the service proxies may present.
    pub allowed_hosts: Vec<String>,
    /// Uppercase methods a network secret is sent with; empty is any.
    pub allowed_methods: Vec<String>,
    /// Path prefixes a network secret is sent to, each matched at a `/`
    /// boundary; empty is any.
    pub allowed_paths: Vec<String>,
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretValue")
            .field("value", &"[REDACTED]")
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_methods", &self.allowed_methods)
            .field("allowed_paths", &self.allowed_paths)
            .finish()
    }
}

/// The secrets one identity's runtime materializes.
///
/// Each read walks `user > global`, marking records used so the audit trail is
/// part of the read.
#[cfg_attr(feature = "test-support", mockall::automock)]
#[async_trait]
pub trait SecretResolver: Send + Sync {
    /// Env-style secrets `user_id` can reach, keyed by secret name. A network
    /// secret is left out, so this map may go to a pod.
    async fn plaintext(&self, user_id: &str) -> Result<HashMap<String, String>, StoreError>;

    /// The secret that answers `key` for `user_id`, network secrets included.
    /// Never hand its value to a pod: check `allowed_hosts` first.
    async fn plaintext_one(
        &self,
        user_id: &str,
        key: &str,
    ) -> Result<Option<SecretValue>, StoreError>;

    /// The network secrets `user_id` reaches, as `(key, allowed_hosts)`. No
    /// value is decrypted.
    async fn network_keys(&self, user_id: &str) -> Result<Vec<(String, Vec<String>)>, StoreError>;
}

/// Which secrets exist for a caller, by name alone.
///
/// Metadata only: no value is decrypted or returned; a caller that needs a
/// value reads it through [`SecretResolver`].
#[cfg_attr(feature = "test-support", mockall::automock)]
#[async_trait]
pub trait SecretCatalog: Send + Sync {
    /// Every secret key `ctx` may see — the global ones plus its own.
    async fn list(&self, ctx: &ScopeContext) -> Result<Vec<String>, StoreError>;
}
