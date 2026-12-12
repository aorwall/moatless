use async_trait::async_trait;
use moatless_types::store::StoreError;
use uuid::Uuid;

/// A user, as a resolved sender is named.
#[derive(Debug, Clone)]
pub struct LinkedUser {
    pub id: Uuid,
    pub login: String,
}

/// A user's identity at an external provider, and the link back to it.
///
/// Links are declared in Helm's `auth.users`; nothing here writes one. A
/// sender with no declared link falls back to the reported address. Each
/// default answers as a directory with no links, for test doubles.
#[cfg_attr(feature = "test-support", mockall::automock)]
#[async_trait]
pub trait ProviderIdentityLink: Send + Sync {
    /// The active user linked to `provider_user_id` at `provider`; a
    /// disabled or unlisted one is `None`, as at sign-in.
    async fn user_at(
        &self,
        _provider: &str,
        _provider_user_id: &str,
    ) -> Result<Option<LinkedUser>, StoreError> {
        Ok(None)
    }

    /// The active user who holds this address.
    async fn user_by_email(&self, _email: &str) -> Result<Option<LinkedUser>, StoreError> {
        Ok(None)
    }

    /// The id a Moatless `login` is known by at `provider` — the reverse of
    /// [`Self::user_at`].
    ///
    /// What an outbound mention needs: the agent names a person in Moatless
    /// terms, and the Adapter can only address them by the provider's own id.
    async fn provider_id_for_login(
        &self,
        _provider: &str,
        _login: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    /// The id `user_id` is known by at `provider`.
    async fn provider_id_for_user(
        &self,
        _provider: &str,
        _user_id: &Uuid,
    ) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    /// The user who connected `provider_user_id` at `provider` by authorizing
    /// an Adapter's app.
    ///
    /// Distinct from [`Self::user_at`]: that reads the directory link a person
    /// establishes, this reads the account behind a stored credential.
    async fn user_who_connected(
        &self,
        _provider: &str,
        _provider_user_id: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    /// The user who connected under `login` at `provider` — the provider's own
    /// handle rather than its opaque id.
    async fn user_with_login(
        &self,
        _provider: &str,
        _login: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(None)
    }
}
