//! Plugin DAO — queries for plugin data access.

use async_trait::async_trait;
use uuid::Uuid;

use super::models::{ActivationRow, ActivationWrite, DeclaredActivation, Plugin, PluginSkill};
use moatless_core::config::DeclaredPlugin;
use moatless_core::db::DbPool;

/// DAO trait for plugin persistence.
#[async_trait]
pub(crate) trait PluginDao: Send + Sync {
    async fn list_all(&self) -> Result<Vec<Plugin>, sqlx::Error>;
    async fn find_by_id(&self, id: &str) -> Result<Option<Plugin>, sqlx::Error>;

    /// Make `plugins` match `declared` in one transaction: create, re-enable,
    /// move a changed `git_url` (clearing its skills and synced version), and
    /// disable the rest, never deleting, so a row keeps its id and records.
    /// A declared plugin's records for everyone become exactly its
    /// `activation` and `skills`; no other record is touched.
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

    /// The records resolution needs for one person in one Workspace.
    ///
    /// Every global record, plus that person's own, plus that Workspace's —
    /// nobody else's. `None` for either omits its records; `(None, None)` is
    /// the global set alone.
    async fn list_activations_for(
        &self,
        user_id: Option<Uuid>,
        workspace_id: Option<&str>,
    ) -> Result<Vec<ActivationRow>, sqlx::Error>;

    /// Set one activation record, replacing whatever it said before, and read
    /// back what now stands. A flag the write left unsaid keeps its stored
    /// value, so the caller is told the record rather than its own request.
    async fn set_activation(&self, write: &ActivationWrite) -> Result<ActivationRow, sqlx::Error>;

    /// Remove one activation record. Clearing a personal or Workspace record
    /// hands it back to whatever the next reach down says, which is not the
    /// same as setting it to off.
    async fn clear_activation(
        &self,
        plugin_id: &str,
        skill_name: Option<String>,
        user_id: Option<Uuid>,
        workspace_id: Option<&str>,
    ) -> Result<bool, sqlx::Error>;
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
            replace_global_activations(&mut tx, plugin).await?;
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

    async fn list_activations_for(
        &self,
        user_id: Option<Uuid>,
        workspace_id: Option<&str>,
    ) -> Result<Vec<ActivationRow>, sqlx::Error> {
        // Three subjects, each admitted on its own terms: the global records
        // always, the named person's own, the named Workspace's. A row belongs
        // to exactly one of them, so these cannot overlap.
        sqlx::query_as::<_, ActivationRow>(
            r#"SELECT plugin_id, skill_name, user_id, workspace_id, enabled,
                      "always", frontload
               FROM plugin_activations
               WHERE (user_id IS NULL AND workspace_id IS NULL)
                  OR user_id = $1
                  OR workspace_id = $2"#,
        )
        .bind(user_id)
        .bind(workspace_id)
        .fetch_all(&self.0)
        .await
    }

    async fn set_activation(&self, write: &ActivationWrite) -> Result<ActivationRow, sqlx::Error> {
        // `COALESCE($6, plugin_activations."always")` is what makes an unsaid
        // flag leave the stored one alone; on the insert half there is no
        // stored one, so it falls to the column default.
        sqlx::query_as::<_, ActivationRow>(
            r#"INSERT INTO plugin_activations (plugin_id, skill_name, user_id, workspace_id, enabled, "always", frontload)
               VALUES ($1, $2, $3, $4, $5, COALESCE($6, false), COALESCE($7, false))
               ON CONFLICT (plugin_id, skill_name, user_id, workspace_id)
               DO UPDATE SET enabled = EXCLUDED.enabled,
                             "always" = COALESCE($6, plugin_activations."always"),
                             frontload = COALESCE($7, plugin_activations.frontload),
                             updated_at = now()
               RETURNING plugin_id, skill_name, user_id, workspace_id, enabled, "always", frontload"#,
        )
        .bind(&write.plugin_id)
        .bind(&write.skill_name)
        .bind(write.user_id)
        .bind(&write.workspace_id)
        .bind(write.enabled)
        .bind(write.always)
        .bind(write.frontload)
        .fetch_one(&self.0)
        .await
    }

    async fn clear_activation(
        &self,
        plugin_id: &str,
        skill_name: Option<String>,
        user_id: Option<Uuid>,
        workspace_id: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        // `IS NOT DISTINCT FROM` so a NULL argument matches the NULL row —
        // plain `=` would never match the global or whole-plugin records.
        let result = sqlx::query(
            r#"DELETE FROM plugin_activations
               WHERE plugin_id = $1
                 AND skill_name IS NOT DISTINCT FROM $2
                 AND user_id IS NOT DISTINCT FROM $3
                 AND workspace_id IS NOT DISTINCT FROM $4"#,
        )
        .bind(plugin_id)
        .bind(&skill_name)
        .bind(user_id)
        .bind(workspace_id)
        .execute(&self.0)
        .await?;
        Ok(result.rows_affected() > 0)
    }
}

/// Replace one declared plugin's records for everyone with what it declares.
async fn replace_global_activations(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    plugin: &DeclaredPlugin,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"DELETE FROM plugin_activations USING plugins
           WHERE plugin_activations.plugin_id = plugins.id AND plugins.name = $1
             AND plugin_activations.user_id IS NULL
             AND plugin_activations.workspace_id IS NULL"#,
    )
    .bind(&plugin.name)
    .execute(&mut **tx)
    .await?;
    let records = plugin
        .activation
        .map(|flags| (None, flags))
        .into_iter()
        .chain(
            plugin
                .skills
                .iter()
                .map(|(skill, flags)| (Some(skill.as_str()), *flags)),
        );
    // `ON CONFLICT` because another replica reconciling at the same start
    // commits its inserts after this delete's snapshot was taken.
    for (skill_name, flags) in records {
        sqlx::query(
            r#"INSERT INTO plugin_activations (plugin_id, skill_name, enabled, "always", frontload)
               SELECT id, $2, $3, $4, $5 FROM plugins WHERE name = $1
               ON CONFLICT ON CONSTRAINT plugin_activations_subject_key
               DO UPDATE SET enabled = EXCLUDED.enabled, "always" = EXCLUDED."always",
                             frontload = EXCLUDED.frontload, updated_at = now()"#,
        )
        .bind(&plugin.name)
        .bind(skill_name)
        .bind(flags.enabled)
        .bind(flags.always)
        .bind(flags.frontload)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Replace every record of one Workspace's reach with `records`, in one
/// transaction, so no resolution reads half of git's declaration.
///
/// `always` and `frontload` are written false: git does not declare them.
pub(crate) async fn replace_workspace_activations(
    db: &DbPool,
    workspace_id: &str,
    records: &[DeclaredActivation],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM plugin_activations WHERE workspace_id = $1")
        .bind(workspace_id)
        .execute(&mut *tx)
        .await?;
    for record in records {
        // `ON CONFLICT` because a concurrent sync of the same Workspace may
        // commit its insert between this delete and this insert.
        sqlx::query(
            r#"INSERT INTO plugin_activations (plugin_id, skill_name, workspace_id, enabled, "always", frontload)
               VALUES ($1, $2, $3, $4, false, false)
               ON CONFLICT (plugin_id, skill_name, user_id, workspace_id)
               DO UPDATE SET enabled = EXCLUDED.enabled, "always" = false,
                             frontload = false, updated_at = now()"#,
        )
        .bind(&record.plugin_id)
        .bind(&record.skill_name)
        .bind(workspace_id)
        .bind(record.enabled)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_db_tests.rs"]
mod db_tests;
