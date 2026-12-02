//! The OAuth2 application a deployment registers for one Forgejo instance.
//!
//! Forgejo is self-hostable, so "Forgejo" names no single host and no single
//! application. A repository's git URL names the host, and that host selects
//! the application its connect flow runs against.

use std::sync::Arc;

use crate::auth::error::AuthError;
use crate::forgejo::dao::{ForgejoInstanceRecord, PgForgejoInstanceDao};
use crate::secret::service::SecretCipher;
use chrono::{DateTime, Utc};

/// A Forgejo instance's OAuth2 application, opened for use.
///
/// Held only for the duration of one call: [`Self::client_secret`] is plaintext
/// and nothing caches it.
pub struct ForgejoOAuthApp {
    pub host: String,
    pub client_id: String,
    pub client_secret: String,
}

/// What an admin screen may see about a registered instance.
pub struct RegisteredForgejoInstance {
    pub host: String,
    pub client_id: String,
    pub ca_bundle_pem: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// What a registration does to the host's stored CA bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaBundleChange<'a> {
    /// Leave a re-registered host's bundle as stored; a new host gets none.
    Keep,
    Clear,
    Set(&'a str),
}

/// The base URL every REST and OAuth call against `host` is built on.
///
/// HTTPS always: `host` is parsed from a Workspace-controlled remote URL, and
/// honouring a scheme from there would let one downgrade the connection its own
/// credential travels over.
pub fn base_url(host: &str) -> String {
    format!("https://{host}")
}

/// The `redirect_uri` every authorization request carries, and the one each
/// registered Forgejo application must list.
///
/// Derived from the frontend origin: the browser reaches this API through the
/// frontend host, which proxies `/api` and is where the `oauth_state` cookie is
/// set.
pub fn callback_url(frontend_url: &str) -> String {
    format!(
        "{}/api/v1/auth/forgejo/callback",
        frontend_url.trim_end_matches('/')
    )
}

/// `host` as it is stored and compared: lowercased, with any scheme, path,
/// query, fragment or trailing dot removed.
///
pub fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// The registered OAuth2 applications, keyed by host.
pub struct ForgejoInstances {
    instances: PgForgejoInstanceDao,
    /// Opens a stored client secret. `None` in a deployment with no encryption
    /// configured, which leaves every registered instance unusable — loudly.
    cipher: Option<Arc<dyn SecretCipher>>,
}

impl ForgejoInstances {
    pub(crate) fn new(
        instances: PgForgejoInstanceDao,
        cipher: Option<Arc<dyn SecretCipher>>,
    ) -> Self {
        Self { instances, cipher }
    }

    /// The application registered for `host`, with its secret opened.
    ///
    /// `Ok(None)` means no application is registered (a PAT is the only way to
    /// connect); `Err` means one exists but can't be read — callers must not
    /// collapse the two.
    pub async fn app(&self, host: &str) -> Result<Option<ForgejoOAuthApp>, AuthError> {
        let Some(record) = self.instances.find_by_host(&normalize_host(host)).await? else {
            return Ok(None);
        };
        let cipher = self.cipher.as_deref().ok_or_else(|| {
            AuthError::Config(format!(
                "The Forgejo application for '{}' cannot be opened: this deployment configures no \
                 secret encryption key",
                record.host
            ))
        })?;
        let client_secret = cipher
            .decrypt_value(&record.host, &record.client_secret)
            .map_err(|e| {
                AuthError::Config(format!(
                    "Failed to decrypt the Forgejo client secret for '{}': {e}",
                    record.host
                ))
            })?;
        Ok(Some(ForgejoOAuthApp {
            host: record.host,
            client_id: record.client_id,
            client_secret,
        }))
    }

    /// Whether `host` has a registered application, without opening its secret.
    ///
    /// With no encryption key configured, every stored secret stays sealed and
    /// no registration is usable; unlike [`Self::app`] this decrypts nothing,
    /// so a screen can ask it per listed host.
    pub async fn app_available(&self, host: &str) -> Result<bool, AuthError> {
        if self.cipher.is_none() {
            // Registering needs a cipher, so no row here is usable.
            tracing::warn!(
                host,
                "No secret encryption key: reporting the Forgejo application unavailable"
            );
            return Ok(false);
        }
        Ok(self
            .instances
            .find_by_host(&normalize_host(host))
            .await?
            .is_some())
    }

    /// The PEM bundle `host` is trusted with on top of the platform's roots.
    pub async fn ca_bundle(&self, host: &str) -> Result<Option<String>, AuthError> {
        self.instances.ca_bundle(&normalize_host(host)).await
    }

    pub async fn list(&self) -> Result<Vec<RegisteredForgejoInstance>, AuthError> {
        Ok(self
            .instances
            .list()
            .await?
            .into_iter()
            .map(|row| RegisteredForgejoInstance {
                host: row.host,
                client_id: row.client_id,
                ca_bundle_pem: row.ca_bundle_pem,
                updated_at: row.updated_at,
            })
            .collect())
    }

    /// Register `host`'s application, replacing any already registered for
    /// it, and change its CA bundle as `ca_bundle` says.
    pub async fn register(
        &self,
        host: &str,
        client_id: &str,
        client_secret: &str,
        ca_bundle: CaBundleChange<'_>,
        actor_id: &str,
    ) -> Result<RegisteredForgejoInstance, AuthError> {
        let host = normalize_host(host);
        if host.is_empty() {
            return Err(AuthError::BadRequest(
                "A Forgejo instance needs a hostname".to_string(),
            ));
        }
        let cipher = self.cipher.as_deref().ok_or_else(|| {
            AuthError::Config(
                "A Forgejo application cannot be stored: this deployment configures no secret \
                 encryption key"
                    .to_string(),
            )
        })?;

        // `host` is the ciphertext's additional authenticated data, so this
        // seals without first reading the row: an id read here and written back
        // is stale the moment a second registration for the same host commits
        // between the two, and the ciphertext it stores can never be opened.
        let sealed = cipher.encrypt(&host, client_secret).map_err(|e| {
            AuthError::Config(format!("Failed to encrypt the Forgejo client secret: {e}"))
        })?;

        let ca_bundle_pem = match ca_bundle {
            CaBundleChange::Set(pem) => Some(pem.to_string()),
            CaBundleChange::Keep | CaBundleChange::Clear => None,
        };
        let (updated_at, ca_bundle_pem) = self
            .instances
            .upsert(
                &ForgejoInstanceRecord {
                    id: format!("fji_{}", uuid::Uuid::new_v4()),
                    host: host.clone(),
                    client_id: client_id.trim().to_string(),
                    client_secret: sealed,
                    ca_bundle_pem,
                },
                ca_bundle == CaBundleChange::Keep,
                actor_id,
            )
            .await?;
        Ok(RegisteredForgejoInstance {
            host,
            client_id: client_id.trim().to_string(),
            ca_bundle_pem,
            updated_at,
        })
    }

    /// Remove `host`'s application. Returns whether one was registered.
    ///
    /// Personal access tokens for `host` are untouched — they authenticate
    /// without an application, so this only closes the connect flow.
    pub async fn remove(&self, host: &str) -> Result<bool, AuthError> {
        self.instances.delete(&normalize_host(host)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_normalizes_to_what_a_remote_url_parses_to() {
        assert_eq!(normalize_host("https://Git.Acme.dev/"), "git.acme.dev");
        assert_eq!(normalize_host(" codeberg.org "), "codeberg.org");
        assert_eq!(normalize_host("git.acme.dev:3000"), "git.acme.dev:3000");
        // A query or a fragment is dropped like a path: what survives has to
        // satisfy `forgejo_instances_host_format_chk`, which admits neither.
        assert_eq!(normalize_host("git.acme.dev?next=/x"), "git.acme.dev");
        assert_eq!(normalize_host("https://git.acme.dev#top"), "git.acme.dev");
    }

    #[test]
    fn the_callback_url_is_one_path_under_the_frontend_origin() {
        assert_eq!(
            callback_url("https://app.example/"),
            "https://app.example/api/v1/auth/forgejo/callback"
        );
    }

    #[test]
    fn a_base_url_is_https_whatever_the_host_was_written_as() {
        // A Workspace controls the remote URL, so honouring a scheme from it
        // would let one downgrade the connection its credential travels over.
        assert_eq!(base_url("git.acme.dev"), "https://git.acme.dev");
    }
}
