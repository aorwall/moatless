//! Lookup for the GitHub Apps a deployment declares in Helm's
//! `connections[provider=github].apps`, keyed by App key; the login App is the
//! one under [`GITHUB_LOGIN_APP_KEY`].

use std::collections::BTreeMap;
use std::sync::Arc;

use tracing::warn;

use crate::auth::error::AuthError;
use crate::auth::github::service::GitHubAppService;
use moatless_types::auth::{GITHUB_LOGIN_APP_KEY, GitHubAppConfig};
use moatless_types::http::HttpTimeouts;

/// Lookup for every GitHub App this installation can use.
pub struct GitHubAppRegistry {
    /// Declared Apps by key. `None` is one whose signing key does not parse,
    /// which answers with an error rather than as absent.
    declared: BTreeMap<String, Option<Arc<GitHubAppService>>>,
}

impl Default for GitHubAppRegistry {
    fn default() -> Self {
        Self::new(
            &[],
            moatless_core::config::DEFAULT_GITHUB_API_BASE,
            moatless_core::config::HttpConfig::default().github,
        )
    }
}

impl GitHubAppRegistry {
    /// Builds the registry over `AuthConfig::declared_github_apps`, each App
    /// calling `api_base` within `http`.
    pub(crate) fn new(declared: &[GitHubAppConfig], api_base: &str, http: HttpTimeouts) -> Self {
        let declared = declared
            .iter()
            .map(|app| {
                let service = GitHubAppService::from_app_config(app, api_base, http);
                if service.is_none() {
                    tracing::error!(
                        app_key = %app.key,
                        "The signing key declared for this GitHub App does not parse; \
                         the App will refuse every use"
                    );
                }
                (app.key.clone(), service.map(Arc::new))
            })
            .collect();
        Self { declared }
    }

    /// Looks up an App by its key. `Ok(None)` means none is declared under it;
    /// `Err` means one is, with a signing key that does not parse.
    pub fn get(&self, key: &str) -> Result<Option<Arc<GitHubAppService>>, AuthError> {
        match self.declared.get(key) {
            None => Ok(None),
            Some(Some(service)) => Ok(Some(Arc::clone(service))),
            Some(None) => Err(AuthError::Config(format!(
                "The signing key declared for GitHub App '{key}' does not parse"
            ))),
        }
    }

    /// Looks up an App by key, or fails with the keys that do exist, for an
    /// admin who just named an App that isn't there.
    pub fn require(&self, key: &str) -> Result<Arc<GitHubAppService>, AuthError> {
        self.get(key)?.ok_or_else(|| {
            AuthError::BadRequest(format!(
                "Unknown GitHub App '{key}'. Declared: {:?}",
                self.keys()
            ))
        })
    }

    /// The login App, when declared with a signing key that parses. This is
    /// what the sign-in path and user token refresh use.
    pub fn default_service(&self) -> Option<Arc<GitHubAppService>> {
        self.declared.get(GITHUB_LOGIN_APP_KEY).cloned().flatten()
    }

    /// Every declared key, in order.
    pub fn keys(&self) -> Vec<String> {
        self.declared.keys().cloned().collect()
    }

    /// Every usable App, in key order. One whose key does not parse is skipped
    /// with a warning rather than failing the listing, so it doesn't hide the
    /// rest from the admin who needs to fix it.
    pub fn entries(&self) -> Vec<(String, Arc<GitHubAppService>)> {
        self.declared
            .iter()
            .filter_map(|(key, service)| {
                if service.is_none() {
                    warn!(app_key = %key, "Skipping declared GitHub App whose signing key does not parse");
                }
                Some((key.clone(), Arc::clone(service.as_ref()?)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A parseable test key, so `from_app_config` produces a real service.
    const TEST_PEM: &str = include_str!("testdata/github_app_test_key.pem");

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

    fn registry(apps: &[GitHubAppConfig]) -> GitHubAppRegistry {
        GitHubAppRegistry::new(
            apps,
            moatless_core::config::DEFAULT_GITHUB_API_BASE,
            moatless_core::config::HttpConfig::default().github,
        )
    }

    #[test]
    fn an_empty_registry_finds_nothing_and_says_so_plainly() {
        let registry = GitHubAppRegistry::default();
        assert!(registry.get("reviewer").expect("get").is_none());
        assert!(registry.default_service().is_none());
        assert!(registry.keys().is_empty());
    }

    #[test]
    fn the_login_app_is_the_declared_default() {
        let registry = registry(&[
            declared("reviewer", TEST_PEM),
            declared("default", TEST_PEM),
        ]);
        assert_eq!(
            registry.default_service().expect("login app").key(),
            "default"
        );
        assert_eq!(registry.keys(), vec!["default", "reviewer"]);
    }

    #[test]
    fn require_names_the_apps_that_do_exist() {
        let registry = registry(&[declared("reviewer", TEST_PEM)]);
        let Err(err) = registry.require("releaser") else {
            panic!("an undeclared key must not resolve");
        };
        assert!(err.to_string().contains("reviewer"));
    }

    #[test]
    fn a_declared_app_with_a_broken_key_refuses_rather_than_reading_as_absent() {
        let registry = registry(&[
            declared("reviewer", "not a pem"),
            declared("default", "not a pem"),
        ]);
        let Err(err) = registry.get("reviewer") else {
            panic!("a declared App with a broken key must not resolve");
        };
        assert!(err.to_string().contains("does not parse"));
        assert!(registry.default_service().is_none());
        assert!(registry.entries().is_empty());
    }
}
