//! Plugin DAO — queries for plugin data access.

use async_trait::async_trait;
use uuid::Uuid;

use super::models::{Plugin, PluginSkill};
use moatless_core::config::DeclaredPlugin;
use moatless_core::db::DbPool;

/// DAO trait for plugin persistence.
#[async_trait]
pub(crate) trait PluginDao: Send + Sync {
    async fn list_all(&self) -> Result<Vec<Plugin>, sqlx::Error>;
    async fn find_by_id(&self, id: &str) -> Result<Option<Plugin>, sqlx::Error>;

    /// Make `plugins` match `declared` in one transaction: create, re-enable,
    /// move a changed `git_url` (clearing its skills and synced version), and
    /// disable the rest, never deleting, so a row keeps its id and skills.
    async fn reconcile_declared(&self, declared: &[DeclaredPlugin]) -> Result<(), sqlx::Error>;

    /// The skills stored for a plugin, by name.
    async fn list_skills(&self, plugin_id: &str) -> Result<Vec<PluginSkill>, sqlx::Error>;

    /// Replace a plugin's stored skills and record the version they were read
    /// at, in one transaction. A sync that got as far as parsing skills but
    /// failed to store them must not leave the version claiming otherwise.
    async fn replace_skills(
        &self,
        plugin_id: &str,
        version: Option<String>,
        skills: &[PluginSkill],
    ) -> Result<(), sqlx::Error>;

    /// Every plugin's stored skills in one query, so resolution does not fan
    /// out per plugin.
    async fn list_all_skills(&self) -> Result<Vec<PluginSkill>, sqlx::Error>;
}

/// PostgreSQL implementation of [`PluginDao`].
pub(crate) struct PgPluginDao(pub(crate) DbPool);

#[async_trait]
impl PluginDao for PgPluginDao {
    async fn list_all(&self) -> Result<Vec<Plugin>, sqlx::Error> {
        sqlx::query_as::<_, Plugin>("SELECT * FROM plugins ORDER BY name ASC")
            .fetch_all(&self.0)
            .await
    }

    async fn find_by_id(&self, id: &str) -> Result<Option<Plugin>, sqlx::Error> {
        sqlx::query_as::<_, Plugin>("SELECT * FROM plugins WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.0)
            .await
    }

    async fn reconcile_declared(&self, declared: &[DeclaredPlugin]) -> Result<(), sqlx::Error> {
        let names: Vec<&str> = declared.iter().map(|d| d.name.as_str()).collect();
        let mut tx = self.0.begin().await?;
        sqlx::query(
            "UPDATE plugins SET disabled_at = now() WHERE disabled_at IS NULL AND NOT (name = ANY($1))",
        )
            .bind(&names)
            .execute(&mut *tx)
            .await?;
        for plugin in declared {
            // Before the update below, while the old URL still tells a moved
            // row apart: otherwise an unreadable new URL would keep serving
            // the old repository's skills, since a sync never stores none.
            sqlx::query(
                r#"DELETE FROM plugin_skills USING plugins
                   WHERE plugin_skills.plugin_id = plugins.id AND plugins.name = $1
                     AND (plugins.git_url <> $2 OR plugins.provider <> $3)"#,
            )
            .bind(&plugin.name)
            .bind(&plugin.git_url)
            .bind(plugin.provider.as_str())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                r#"INSERT INTO plugins (id, name, git_url, provider)
                   VALUES ($1, $2, $3, $4)
                   ON CONFLICT (name) DO UPDATE
                   SET git_url = EXCLUDED.git_url,
                       provider = EXCLUDED.provider,
                       synced_version = CASE WHEN plugins.git_url = EXCLUDED.git_url
                                                  AND plugins.provider = EXCLUDED.provider
                                             THEN plugins.synced_version END,
                       synced_at = CASE WHEN plugins.git_url = EXCLUDED.git_url
                                             AND plugins.provider = EXCLUDED.provider
                                        THEN plugins.synced_at END,
                       disabled_at = NULL, updated_at = now()
                   WHERE plugins.git_url <> EXCLUDED.git_url
                      OR plugins.provider <> EXCLUDED.provider
                      OR plugins.disabled_at IS NOT NULL"#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&plugin.name)
            .bind(&plugin.git_url)
            .bind(plugin.provider.as_str())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    async fn list_skills(&self, plugin_id: &str) -> Result<Vec<PluginSkill>, sqlx::Error> {
        sqlx::query_as::<_, PluginSkill>(
            "SELECT plugin_id, name, description, path FROM plugin_skills WHERE plugin_id = $1 ORDER BY name ASC",
        )
        .bind(plugin_id)
        .fetch_all(&self.0)
        .await
    }

    async fn replace_skills(
        &self,
        plugin_id: &str,
        version: Option<String>,
        skills: &[PluginSkill],
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.0.begin().await?;

        sqlx::query("DELETE FROM plugin_skills WHERE plugin_id = $1")
            .bind(plugin_id)
            .execute(&mut *tx)
            .await?;

        for skill in skills {
            sqlx::query(
                "INSERT INTO plugin_skills (plugin_id, name, description, path) VALUES ($1, $2, $3, $4)",
            )
            .bind(plugin_id)
            .bind(&skill.name)
            .bind(&skill.description)
            .bind(&skill.path)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query("UPDATE plugins SET synced_version = $2, synced_at = now() WHERE id = $1")
            .bind(plugin_id)
            .bind(&version)
            .execute(&mut *tx)
            .await?;

        tx.commit().await
    }

    async fn list_all_skills(&self) -> Result<Vec<PluginSkill>, sqlx::Error> {
        sqlx::query_as::<_, PluginSkill>(
            "SELECT plugin_id, name, description, path FROM plugin_skills ORDER BY plugin_id, name",
        )
        .fetch_all(&self.0)
        .await
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_db_tests.rs"]
mod db_tests;
