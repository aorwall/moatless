//! Lookup for configured GitHub Apps, keyed by App key.
//!
//! Apps are declared in Helm (`connections[provider=github].apps`), the login App among them
//! under [`GITHUB_LOGIN_APP_KEY`], or live in [`crate::adapter_apps::dao`]; a
//! declared key always wins over a stored row.
//! Stored Apps are read fresh on each use, caching only what an App *has
//! obtained from GitHub* (tokens, installation ids, bot identity) against its
//! stored record — editing an App discards only that App's tokens.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::RwLock;
use tracing::warn;

use crate::adapter_apps::dao::{AdapterAppDao, GitHubAppRecord};
use crate::auth::error::AuthError;
use crate::auth::github::service::GitHubAppService;
use crate::secret::service::SecretCipher;
use moatless_types::auth::{GITHUB_LOGIN_APP_KEY, GitHubAppConfig};
use moatless_types::http::HttpTimeouts;

/// A live App service, and which stored record it was built from.
///
/// The record id is held alongside the revision because revision alone doesn't
/// identify a record: a re-registered App under the same key restarts at
/// revision 1 too, so a backend keying on revision alone would keep minting
/// tokens with the deleted signing key.
struct CachedApp {
    record_id: String,
    revision: i32,
    service: Arc<GitHubAppService>,
}

/// Lookup for every GitHub App this installation can use.
pub struct GitHubAppRegistry {
    /// Apps declared in Helm, by key. `None` is a declared App whose signing
    /// key does not parse: it answers with an error rather than falling
    /// through to a stored row under the same key.
    declared: HashMap<String, Option<Arc<GitHubAppService>>>,
    /// Durable state for admin-registered Apps. Absent in minimal wiring (no
    /// database), where only the login App exists.
    store: Option<Arc<dyn AdapterAppDao>>,
    /// Needed to open a stored signing key. Absent when the installation has no
    /// encryption configured, which makes stored Apps unusable — loudly.
    cipher: Option<Arc<dyn SecretCipher>>,
    /// Services built from stored records, held against the record they came
    /// from.
    cache: RwLock<HashMap<String, CachedApp>>,
    /// GitHub REST API root every App built here calls, from
    /// `Config::github_api_base`.
    api_base: String,
    /// Bounds every App built here calls `api_base` within, from
    /// `Config::http`.
    http: HttpTimeouts,
}

impl Default for GitHubAppRegistry {
    fn default() -> Self {
        Self::new(
            &[],
            None,
            None,
            moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            moatless_core::config::HttpConfig::default().github,
        )
    }
}

impl GitHubAppRegistry {
    /// Builds the registry over the Apps `declared` in
    /// `AuthConfig::declared_github_apps`, which can't change afterward, and
    /// `store`, read at the moment an App is asked for.
    pub(crate) fn new(
        declared: &[GitHubAppConfig],
        store: Option<Arc<dyn AdapterAppDao>>,
        cipher: Option<Arc<dyn SecretCipher>>,
        api_base: String,
        http: HttpTimeouts,
    ) -> Self {
        let mut registry = Self {
            declared: HashMap::new(),
            store,
            cipher,
            cache: RwLock::new(HashMap::new()),
            api_base,
            http,
        };
        for app in declared {
            let service = GitHubAppService::from_app_config(app, &registry.api_base, registry.http);
            if service.is_none() {
                tracing::error!(
                    app_key = %app.key,
                    "The signing key declared for this GitHub App in connections[provider=github].apps does not parse; \
                     the App will refuse every use"
                );
            }
            registry
                .declared
                .insert(app.key.clone(), service.map(Arc::new));
        }
        registry
    }

    /// Whether `key` names an App declared in Helm, which no admin command
    /// may register, rotate or remove.
    pub fn is_declared(&self, key: &str) -> bool {
        self.declared.contains_key(key)
    }

    /// Warn once per stored registration whose key Helm now declares: the row
    /// is ignored, and stays in the database until someone removes it by
    /// hand.
    pub async fn warn_shadowed_registrations(&self) {
        let Some(store) = &self.store else {
            return;
        };
        if self.declared.is_empty() {
            return;
        }
        match store.list_github_apps().await {
            Ok(records) => {
                for record in records.iter().filter(|r| self.is_declared(&r.app_key)) {
                    warn!(
                        app_key = %record.app_key,
                        stored_app_id = record.app_id,
                        "A stored GitHub App registration is ignored because connections[provider=github].apps \
                         declares the same key; delete its adapter_apps row"
                    );
                }
            }
            Err(error) => {
                warn!(%error, "Could not check stored GitHub Apps against connections[provider=github].apps");
            }
        }
    }

    /// Looks up an App by its key.
    ///
    /// `Ok(None)` means no App is registered under that key; `Err` means
    /// durable state couldn't be read — an unhealthy installation, not a
    /// missing registration. Callers must not collapse the two.
    pub async fn get(&self, key: &str) -> Result<Option<Arc<GitHubAppService>>, AuthError> {
        if let Some(declared) = self.declared.get(key) {
            return declared.clone().map(Some).ok_or_else(|| {
                AuthError::Config(format!(
                    "The signing key declared for GitHub App '{key}' in connections[provider=github].apps does not parse"
                ))
            });
        }

        let Some(store) = &self.store else {
            return Ok(None);
        };
        let Some(record) = store.find_github_app_by_key(key).await? else {
            // A stale cache entry for an App that has since been removed must
            // not keep answering.
            self.cache.write().await.remove(key);
            return Ok(None);
        };

        if let Some(cached) = self.cache.read().await.get(key)
            && cached.record_id == record.id
            && cached.revision == record.revision
        {
            return Ok(Some(Arc::clone(&cached.service)));
        }

        let service = Arc::new(self.build(&record)?);
        self.cache.write().await.insert(
            key.to_string(),
            CachedApp {
                record_id: record.id.clone(),
                revision: record.revision,
                service: Arc::clone(&service),
            },
        );
        Ok(Some(service))
    }

    /// Looks up an App by key, or fails with the keys that do exist.
    ///
    /// Read by an admin who just named an App that isn't there, so the error
    /// lists what is.
    pub async fn require(&self, key: &str) -> Result<Arc<GitHubAppService>, AuthError> {
        match self.get(key).await? {
            Some(app) => Ok(app),
            None => Err(AuthError::BadRequest(format!(
                "Unknown GitHub App '{key}'. Registered: {:?}",
                self.keys().await.unwrap_or_default()
            ))),
        }
    }

    fn build(&self, record: &GitHubAppRecord) -> Result<GitHubAppService, AuthError> {
        let Some(cipher) = &self.cipher else {
            return Err(AuthError::Config(format!(
                "GitHub App '{}' is stored but this installation has no encryption configured, \
                 so its signing key cannot be read",
                record.app_key
            )));
        };
        let pem = record.private_key_pem(cipher.as_ref())?;
        GitHubAppService::from_record(record, &pem, &self.api_base, self.http).ok_or_else(|| {
            AuthError::Config(format!(
                "The stored signing key for GitHub App '{}' could not be read",
                record.app_key
            ))
        })
    }

    /// The login App under [`GITHUB_LOGIN_APP_KEY`], when declared with a
    /// signing key that parses. This is what the sign-in path and user token
    /// refresh use.
    pub fn default_service(&self) -> Option<Arc<GitHubAppService>> {
        self.declared.get(GITHUB_LOGIN_APP_KEY).cloned().flatten()
    }

    /// Every key currently available, login App included.
    pub async fn keys(&self) -> Result<Vec<String>, AuthError> {
        let mut keys: Vec<String> = self.declared.keys().cloned().collect();
        if let Some(store) = &self.store {
            keys.extend(
                store
                    .list_github_apps()
                    .await?
                    .into_iter()
                    .map(|r| r.app_key),
            );
        }
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    /// Every App currently available, in stable key order.
    ///
    /// An App whose stored key can't be opened is skipped with a warning rather
    /// than failing the listing, so one broken registration doesn't hide the
    /// rest from the admin who needs to fix it.
    pub async fn entries(&self) -> Result<Vec<(String, Arc<GitHubAppService>)>, AuthError> {
        let mut entries: Vec<(String, Arc<GitHubAppService>)> = Vec::new();
        for (key, service) in &self.declared {
            if let Some(service) = service {
                entries.push((key.clone(), Arc::clone(service)));
            } else {
                warn!(
                    app_key = %key,
                    "Skipping declared GitHub App whose signing key does not parse"
                );
            }
        }
        if let Some(store) = &self.store {
            for record in store.list_github_apps().await? {
                if self.is_declared(&record.app_key) {
                    continue;
                }
                match self.get(&record.app_key).await {
                    Ok(Some(service)) => entries.push((record.app_key, service)),
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            app_key = %record.app_key,
                            error = %e,
                            "Skipping GitHub App whose stored signing key could not be read"
                        );
                    }
                }
            }
        }
        entries.sort_by(|(left, _), (right, _)| left.cmp(right));
        Ok(entries)
    }

    /// Durable state behind admin-registered Apps, when this wiring has any.
    pub(crate) fn store(&self) -> Option<&Arc<dyn AdapterAppDao>> {
        self.store.as_ref()
    }

    /// The cipher stored keys are sealed with, when configured.
    pub(crate) fn cipher(&self) -> Option<&Arc<dyn SecretCipher>> {
        self.cipher.as_ref()
    }

    /// Forget an App's obtained tokens. Called after a registration changes, so
    /// the backend that took the request does not serve its own stale tokens
    /// until the next revision check.
    pub async fn forget(&self, key: &str) {
        self.cache.write().await.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter_apps::dao::NewGitHubApp;
    use crate::adapter_apps::dao::test_support::InMemoryAdapterAppDao;
    use crate::secret::service::LocalEnvelopeSecretCipher;
    use moatless_types::secret::SecretsConfig;

    /// A parseable test key, so `from_record` produces a real service.
    const TEST_PEM: &str = include_str!("testdata/github_app_test_key.pem");

    fn cipher() -> Arc<dyn SecretCipher> {
        LocalEnvelopeSecretCipher::from_config(&SecretsConfig {
            encryption_key: Some("0123456789abcdef0123456789abcdef".into()),
            kms_key_id: None,
        })
        .expect("cipher")
    }

    fn record(app_key: &str, cipher: &dyn SecretCipher) -> GitHubAppRecord {
        GitHubAppRecord::seal(
            NewGitHubApp {
                app_key: app_key.to_string(),
                app_id: 42,
                name: "Reviewer".into(),
                slug: "reviewer".into(),
                bot_login: "reviewer[bot]".into(),
                private_key_pem: TEST_PEM.to_string(),
                default_installation_id: None,
            },
            cipher,
            None,
        )
        .expect("seal")
    }

    fn registry(
        store: Arc<InMemoryAdapterAppDao>,
        cipher: Arc<dyn SecretCipher>,
    ) -> GitHubAppRegistry {
        GitHubAppRegistry {
            declared: HashMap::new(),
            store: Some(store),
            cipher: Some(cipher),
            cache: RwLock::new(HashMap::new()),
            api_base: moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            http: moatless_core::config::HttpConfig::default().github,
        }
    }

    #[tokio::test]
    async fn an_empty_registry_finds_nothing_and_says_so_plainly() {
        let registry = GitHubAppRegistry::default();
        assert!(registry.get("reviewer").await.expect("get").is_none());
        assert!(registry.default_service().is_none());
        assert!(registry.keys().await.expect("keys").is_empty());
    }

    #[tokio::test]
    async fn an_app_registered_after_the_registry_was_built_is_found() {
        // The whole point of decision 2: no restart, no reload call.
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        let registry = registry(Arc::clone(&store), Arc::clone(&cipher));

        assert!(registry.get("reviewer").await.expect("get").is_none());
        store.put(record("reviewer", cipher.as_ref()));
        assert!(registry.get("reviewer").await.expect("get").is_some());
    }

    #[tokio::test]
    async fn an_unchanged_record_keeps_the_same_live_service() {
        // Obtained tokens live inside the service, so an unchanged record must
        // return the same instance rather than a fresh one.
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        let registry = registry(Arc::clone(&store), Arc::clone(&cipher));
        store.put(record("reviewer", cipher.as_ref()));

        let first = registry.get("reviewer").await.expect("get").expect("app");
        let second = registry.get("reviewer").await.expect("get").expect("app");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn an_edited_record_replaces_only_its_own_service() {
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        let registry = registry(Arc::clone(&store), Arc::clone(&cipher));
        store.put(record("reviewer", cipher.as_ref()));
        store.put(record("releaser", cipher.as_ref()));

        let reviewer_before = registry.get("reviewer").await.expect("get").expect("app");
        let releaser_before = registry.get("releaser").await.expect("get").expect("app");

        store.bump_revision("reviewer");

        let reviewer_after = registry.get("reviewer").await.expect("get").expect("app");
        let releaser_after = registry.get("releaser").await.expect("get").expect("app");

        assert!(!Arc::ptr_eq(&reviewer_before, &reviewer_after));
        assert!(Arc::ptr_eq(&releaser_before, &releaser_after));
    }

    #[tokio::test]
    async fn a_key_reused_by_a_new_registration_does_not_serve_the_deleted_one() {
        // Removing an App and registering another under the same name produces
        // a different record that also starts at revision 1. Keying the cache
        // on the revision alone would go on minting tokens with the deleted
        // signing key.
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        let registry = registry(Arc::clone(&store), Arc::clone(&cipher));
        store.put(record("reviewer", cipher.as_ref()));

        let before = registry.get("reviewer").await.expect("get").expect("app");

        let replacement = record("reviewer", cipher.as_ref());
        assert_eq!(replacement.revision, 1, "a new record starts at revision 1");
        store.delete_github_app("reviewer").await.expect("delete");
        store.put(replacement);

        let after = registry.get("reviewer").await.expect("get").expect("app");
        assert!(!Arc::ptr_eq(&before, &after));
    }

    #[tokio::test]
    async fn a_removed_app_stops_answering_even_though_it_was_cached() {
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        let registry = registry(Arc::clone(&store), Arc::clone(&cipher));
        store.put(record("reviewer", cipher.as_ref()));

        assert!(registry.get("reviewer").await.expect("get").is_some());
        store.delete_github_app("reviewer").await.expect("delete");
        assert!(registry.get("reviewer").await.expect("get").is_none());
    }

    #[tokio::test]
    async fn an_unreadable_store_is_an_error_not_an_absent_app() {
        // Collapsing these two would tell an admin to register an App that is
        // already there, every time the database hiccups.
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        let registry = registry(Arc::clone(&store), Arc::clone(&cipher));
        store.put(record("reviewer", cipher.as_ref()));
        *store.fail_reads.lock().expect("lock") = true;

        assert!(registry.get("reviewer").await.is_err());
    }

    #[tokio::test]
    async fn a_stored_app_without_encryption_configured_fails_loudly() {
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        store.put(record("reviewer", cipher.as_ref()));
        let registry = GitHubAppRegistry {
            declared: HashMap::new(),
            store: Some(store),
            cipher: None,
            cache: RwLock::new(HashMap::new()),
            api_base: moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            http: moatless_core::config::HttpConfig::default().github,
        };

        let Err(err) = registry.get("reviewer").await else {
            panic!("a stored App with no cipher must not resolve");
        };
        assert!(err.to_string().contains("encryption"));
    }

    #[tokio::test]
    async fn require_names_the_apps_that_do_exist() {
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        let registry = registry(Arc::clone(&store), Arc::clone(&cipher));
        store.put(record("reviewer", cipher.as_ref()));

        let Err(err) = registry.require("releaser").await else {
            panic!("an unregistered key must not resolve");
        };
        assert!(err.to_string().contains("reviewer"));
    }

    fn declared(key: &str, pem: &str) -> GitHubAppConfig {
        GitHubAppConfig {
            key: key.to_string(),
            app_id: 7,
            private_key: pem.to_string(),
            client_id: None,
            client_secret: None,
            default_installation_id: None,
        }
    }

    #[tokio::test]
    async fn a_declared_app_wins_over_a_stored_row_under_its_key() {
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        store.put(record("reviewer", cipher.as_ref()));
        let registry = GitHubAppRegistry::new(
            &[declared("reviewer", TEST_PEM)],
            Some(Arc::clone(&store) as Arc<dyn AdapterAppDao>),
            Some(Arc::clone(&cipher)),
            moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            moatless_core::config::HttpConfig::default().github,
        );

        let entries = registry.entries().await.expect("entries");
        assert_eq!(entries.len(), 1, "the stored row is not listed beside it");
        assert_eq!(registry.keys().await.expect("keys"), vec!["reviewer"]);
        assert!(registry.is_declared("reviewer"));

        // Served without reading the store at all.
        *store.fail_reads.lock().expect("lock") = true;
        assert!(registry.get("reviewer").await.expect("get").is_some());
    }

    #[tokio::test]
    async fn a_declared_app_with_a_broken_key_refuses_rather_than_falling_through() {
        let store = Arc::new(InMemoryAdapterAppDao::default());
        let cipher = cipher();
        store.put(record("reviewer", cipher.as_ref()));
        let registry = GitHubAppRegistry::new(
            &[declared("reviewer", "not a pem")],
            Some(Arc::clone(&store) as Arc<dyn AdapterAppDao>),
            Some(Arc::clone(&cipher)),
            moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            moatless_core::config::HttpConfig::default().github,
        );

        let Err(err) = registry.get("reviewer").await else {
            panic!("a declared App with a broken key must not resolve");
        };
        assert!(err.to_string().contains("declared"));
        assert!(registry.entries().await.expect("entries").is_empty());
    }
}
