//! Durable storage for the Slack and Linear Adapter apps an admin saves.
//!
//! GitHub Apps are not stored here: every one is declared in Helm's
//! `connections[provider=github].apps`.

use async_trait::async_trait;

use crate::adapter_apps::{SealedAdapterApp, StoredAdapterApp};
use crate::auth::error::AuthError;
use moatless_core::db::DbPool;

/// Durable state behind Adapter app administration.
#[async_trait]
pub(crate) trait AdapterAppDao: Send + Sync {
    async fn list_adapter_apps(&self) -> Result<Vec<StoredAdapterApp>, AuthError>;

    async fn upsert_adapter_app(
        &self,
        input: SealedAdapterApp,
        actor_id: &str,
    ) -> Result<StoredAdapterApp, AuthError>;

    async fn delete_adapter_app(
        &self,
        adapter_kind: &str,
        app_key: &str,
    ) -> Result<bool, AuthError>;
}

pub(crate) struct PgAdapterAppDao(pub(crate) DbPool);

#[async_trait]
impl AdapterAppDao for PgAdapterAppDao {
    async fn list_adapter_apps(&self) -> Result<Vec<StoredAdapterApp>, AuthError> {
        super::app_dao::list_adapter_apps(&self.0).await
    }

    async fn upsert_adapter_app(
        &self,
        input: SealedAdapterApp,
        actor_id: &str,
    ) -> Result<StoredAdapterApp, AuthError> {
        super::app_dao::upsert(&self.0, input, actor_id).await
    }

    async fn delete_adapter_app(
        &self,
        adapter_kind: &str,
        app_key: &str,
    ) -> Result<bool, AuthError> {
        super::app_dao::delete_adapter_app(&self.0, adapter_kind, app_key).await
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    #![allow(
        clippy::expect_used,
        reason = "poisoned test-fixture mutexes should fail the test immediately"
    )]

    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::{AdapterAppDao, AuthError};
    use async_trait::async_trait;

    /// In-memory store for administration tests.
    #[derive(Default)]
    pub struct InMemoryAdapterAppDao {
        adapter_apps: Mutex<HashMap<(String, String), crate::adapter_apps::StoredAdapterApp>>,
    }

    #[async_trait]
    impl AdapterAppDao for InMemoryAdapterAppDao {
        async fn list_adapter_apps(
            &self,
        ) -> Result<Vec<crate::adapter_apps::StoredAdapterApp>, AuthError> {
            let mut apps: Vec<_> = self
                .adapter_apps
                .lock()
                .expect("lock")
                .values()
                .cloned()
                .collect();
            apps.sort_by(|a, b| (&a.adapter_kind, &a.app_key).cmp(&(&b.adapter_kind, &b.app_key)));
            Ok(apps)
        }

        async fn upsert_adapter_app(
            &self,
            input: crate::adapter_apps::SealedAdapterApp,
            _actor_id: &str,
        ) -> Result<crate::adapter_apps::StoredAdapterApp, AuthError> {
            let key = (input.adapter_kind.to_string(), input.app_key.clone());
            let mut apps = self.adapter_apps.lock().expect("lock");
            let revision = apps.get(&key).map_or(1, |app| app.revision + 1);
            let app = crate::adapter_apps::StoredAdapterApp {
                id: crate::adapter_apps::app_id(input.adapter_kind, &input.app_key),
                adapter_kind: input.adapter_kind.to_string(),
                app_key: input.app_key,
                display_name: input.display_name,
                config_json: input.config_json,
                secret_fingerprints: input
                    .fingerprints
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(name, value)| {
                        value
                            .as_str()
                            .map(|value| (name.clone(), value.to_string()))
                    })
                    .collect(),
                revision,
                updated_at: chrono::Utc::now(),
            };
            apps.insert(key, app.clone());
            Ok(app)
        }

        async fn delete_adapter_app(
            &self,
            adapter_kind: &str,
            app_key: &str,
        ) -> Result<bool, AuthError> {
            Ok(self
                .adapter_apps
                .lock()
                .expect("lock")
                .remove(&(adapter_kind.to_string(), app_key.to_string()))
                .is_some())
        }
    }
}
