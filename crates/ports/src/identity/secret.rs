use async_trait::async_trait;
use moatless_types::access_control::{Scope, ScopeContext};
use moatless_types::store::StoreError;
use std::collections::HashMap;

/// The secrets one identity's runtime materializes.
///
/// Each read walks `user > global`, marking records used so the audit trail is
/// part of the read.
#[cfg_attr(feature = "test-support", mockall::automock)]
#[async_trait]
pub trait SecretResolver: Send + Sync {
    /// Env-style secrets `user_id` can reach, keyed by secret name. A network
    /// secret stored before route secrets never answers. The backend's own use
    /// only: a sandbox reads a value by name, through [`Self::plaintext_one`].
    async fn plaintext(&self, user_id: &str) -> Result<HashMap<String, String>, StoreError>;

    /// The value [`Self::plaintext`] would give `key`, decrypting that secret
    /// alone.
    async fn plaintext_one(&self, user_id: &str, key: &str) -> Result<Option<String>, StoreError>;

    /// The scope whose secret answers each key [`Self::plaintext`] would
    /// return, decrypting nothing and marking nothing used.
    async fn origins(&self, user_id: &str) -> Result<HashMap<String, Scope>, StoreError>;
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
