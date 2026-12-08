//! Artifact DAO — queries for `task_artifacts`.

use async_trait::async_trait;
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use super::models::{Artifact, ArtifactVersion, DataAccess, NewFork, Reservation};
use crate::conversation::projector::Projector;
use crate::record_access::{StoredLabel, narrowable_sql, narrowed_sql};
use crate::task_event::models::InsertTaskEvent;
use moatless_core::db::DbPool;
use moatless_types::activity::ArtifactShown;
use moatless_types::event::EventType;
use moatless_types::task::{TaskSubType, Visibility};

// Wildcards change cached result metadata when a migration adds or drops an
// unrelated column; both reads and `RETURNING` need a stable result shape.
const ARTIFACT_COLUMNS: &str = "artifact_id, task_id, slug, title, reserved_version,
    latest_version, published_versions, inline_versions, accepts_data, notify_on_data,
    record_rules, collections, visibility, forked_from_artifact_id, forked_from_version,
    created_by, created_at, updated_at, writer_task_id, sealed_profile";

/// DAO trait for Artifact persistence. Callers check Task access first:
/// `task_artifacts` carries no scope columns of its own.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ArtifactDao: Send + Sync {
    /// Reserve the next version of `(task_id, slug)`, creating the row and its
    /// own record collection as `new_artifact_id` when the slug is new. Two
    /// concurrent publishes to one slug reserve different versions. An
    /// existing row takes [`StoredLabel::narrowed`], and answers `None` when
    /// that refuses.
    async fn reserve_version(
        &self,
        new_artifact_id: &str,
        task_id: &str,
        slug: &str,
        title: &str,
        created_by: &str,
        label: &StoredLabel,
    ) -> Result<Option<Reservation>, sqlx::Error>;
    /// Publish `version` with its [`ArtifactVersion`] and return the row, or
    /// `None` when no row carries `artifact_id`. Only a newer version sets the
    /// other arguments; a `None` visibility keeps the row's. `shown` adds it to
    /// `inline_versions` and stores its `artifact_shown` event in one go.
    async fn commit_version(
        &self,
        artifact_id: &str,
        version: i32,
        title: &str,
        data: &DataAccess,
        visibility: Option<Visibility>,
        shown: Option<ArtifactShown>,
    ) -> Result<Option<Artifact>, sqlx::Error>;
    /// Set a published Artifact's visibility and return the row, or `None` when
    /// no published row carries `artifact_id`. Leaves `updated_at` alone: it
    /// orders the list by when a page last changed.
    async fn set_visibility(
        &self,
        artifact_id: &str,
        visibility: Visibility,
    ) -> Result<Option<Artifact>, sqlx::Error>;
    /// Find an Artifact by id, published or not.
    async fn find_by_id(&self, artifact_id: &str) -> Result<Option<Artifact>, sqlx::Error>;
    /// The Task's published Artifacts, most recently updated first.
    async fn list_for_task(&self, task_id: &str) -> Result<Vec<Artifact>, sqlx::Error>;
    /// The recorded versions of an Artifact, oldest first.
    async fn list_versions(&self, artifact_id: &str) -> Result<Vec<ArtifactVersion>, sqlx::Error>;
    /// Insert `fork` as a private Artifact whose version 1 is published, with
    /// its own record collection, and return the row. Fails on a slug the
    /// Task already holds rather than appending to that Artifact.
    async fn insert_fork(&self, fork: &NewFork) -> Result<Artifact, sqlx::Error>;
}

/// PostgreSQL implementation of [`ArtifactDao`].
pub struct PgArtifactDao(pub DbPool);

#[async_trait]
impl ArtifactDao for PgArtifactDao {
    async fn reserve_version(
        &self,
        new_artifact_id: &str,
        task_id: &str,
        slug: &str,
        title: &str,
        created_by: &str,
        label: &StoredLabel,
    ) -> Result<Option<Reservation>, sqlx::Error> {
        let narrowed = narrowed_sql("task_artifacts.", "$6::text", "$7::text");
        let narrowable = narrowable_sql("task_artifacts.", "$7::text");
        // The collection row references the Artifact row this statement
        // inserts; a foreign key is checked at the end of the statement, so
        // the one statement satisfies it.
        sqlx::query_as::<_, Reservation>(AssertSqlSafe(format!(
            r#"WITH reserved AS (
                   INSERT INTO task_artifacts (artifact_id, task_id, slug, title, created_by,
                                               writer_task_id, sealed_profile)
                   VALUES ($1, $2, $3, $4, $5, $6, $7)
                   ON CONFLICT (task_id, slug)
                   DO UPDATE SET reserved_version = task_artifacts.reserved_version + 1,
                       {narrowed}
                   WHERE {narrowable}
                   RETURNING artifact_id, reserved_version
               ), collection AS (
                   INSERT INTO record_collections
                       (collection_id, scope_kind, scope_id, name, artifact_id, created_by_task_id,
                        created_by_user_id)
                   SELECT artifact_id, 'artifact', artifact_id, '', artifact_id, $2, $5
                   FROM reserved
                   ON CONFLICT DO NOTHING
               )
               SELECT artifact_id, reserved_version FROM reserved"#
        )))
        .bind(new_artifact_id)
        .bind(task_id)
        .bind(slug)
        .bind(title)
        .bind(created_by)
        .bind(&label.writer_task_id)
        .bind(&label.sealed_profile)
        .fetch_optional(&self.0)
        .await
    }

    async fn commit_version(
        &self,
        artifact_id: &str,
        version: i32,
        title: &str,
        data: &DataAccess,
        visibility: Option<Visibility>,
        shown: Option<ArtifactShown>,
    ) -> Result<Option<Artifact>, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let row = sqlx::query_as::<_, Artifact>(AssertSqlSafe(format!(
            r#"UPDATE task_artifacts SET
                   title = CASE WHEN $2 > latest_version THEN $3 ELSE title END,
                   latest_version = GREATEST(latest_version, $2),
                   published_versions = array_append(published_versions, $2),
                   inline_versions = CASE WHEN $4 THEN array_append(inline_versions, $2)
                                          ELSE inline_versions END,
                   accepts_data = CASE WHEN $2 > latest_version THEN $5 ELSE accepts_data END,
                   notify_on_data = CASE WHEN $2 > latest_version THEN $6
                                         ELSE notify_on_data END,
                   visibility = CASE WHEN $2 > latest_version THEN COALESCE($7, visibility)
                                     ELSE visibility END,
                   record_rules = CASE WHEN $2 > latest_version THEN $8
                                       ELSE record_rules END,
                   collections = CASE WHEN $2 > latest_version THEN $9
                                      ELSE collections END,
                   updated_at = now()
               WHERE artifact_id = $1
               RETURNING {ARTIFACT_COLUMNS}"#,
        )))
        .bind(artifact_id)
        .bind(version)
        .bind(title)
        .bind(shown.is_some())
        .bind(data.accepts_data)
        .bind(data.notify_on_data)
        .bind(visibility.map(Visibility::as_str))
        .bind(data.rules.as_ref().map(sqlx::types::Json))
        .bind(sqlx::types::Json(&data.collections))
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = &row {
            sqlx::query(
                r#"INSERT INTO task_artifact_versions (artifact_id, version, turn_number)
                   VALUES ($1, $2, (SELECT MAX(turn_number) FROM task_turns WHERE task_id = $3))
                   ON CONFLICT DO NOTHING"#,
            )
            .bind(artifact_id)
            .bind(version)
            .bind(&row.task_id)
            .execute(&mut *tx)
            .await?;
        }
        if let (Some(row), Some(shown)) = (&row, &shown) {
            let event = shown_event(&mut tx, &row.task_id, shown).await?;
            crate::task_event::dao::insert_in(&mut tx, &event).await?;
            Projector.on_task_event(&mut tx, &event).await?;
        }
        tx.commit().await?;
        Ok(row)
    }

    async fn set_visibility(
        &self,
        artifact_id: &str,
        visibility: Visibility,
    ) -> Result<Option<Artifact>, sqlx::Error> {
        sqlx::query_as::<_, Artifact>(AssertSqlSafe(format!(
            r#"UPDATE task_artifacts SET visibility = $2
               WHERE artifact_id = $1 AND latest_version > 0
               RETURNING {ARTIFACT_COLUMNS}"#,
        )))
        .bind(artifact_id)
        .bind(visibility.as_str())
        .fetch_optional(&self.0)
        .await
    }

    async fn find_by_id(&self, artifact_id: &str) -> Result<Option<Artifact>, sqlx::Error> {
        sqlx::query_as::<_, Artifact>(AssertSqlSafe(format!(
            "SELECT {ARTIFACT_COLUMNS} FROM task_artifacts WHERE artifact_id = $1"
        )))
        .bind(artifact_id)
        .fetch_optional(&self.0)
        .await
    }

    async fn list_for_task(&self, task_id: &str) -> Result<Vec<Artifact>, sqlx::Error> {
        sqlx::query_as::<_, Artifact>(AssertSqlSafe(format!(
            r#"SELECT {ARTIFACT_COLUMNS} FROM task_artifacts
               WHERE task_id = $1 AND latest_version > 0
               ORDER BY updated_at DESC, artifact_id"#,
        )))
        .bind(task_id)
        .fetch_all(&self.0)
        .await
    }

    async fn list_versions(&self, artifact_id: &str) -> Result<Vec<ArtifactVersion>, sqlx::Error> {
        sqlx::query_as::<_, ArtifactVersion>(
            r#"SELECT version, published_at, turn_number FROM task_artifact_versions
               WHERE artifact_id = $1 ORDER BY version"#,
        )
        .bind(artifact_id)
        .fetch_all(&self.0)
        .await
    }

    async fn insert_fork(&self, fork: &NewFork) -> Result<Artifact, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let row = sqlx::query_as::<_, Artifact>(AssertSqlSafe(format!(
            r#"INSERT INTO task_artifacts
                   (artifact_id, task_id, slug, title, created_by, reserved_version,
                    latest_version, published_versions, accepts_data, record_rules,
                    visibility, forked_from_artifact_id, forked_from_version,
                    writer_task_id, sealed_profile)
               VALUES ($1, $2, $3, $4, $5, 1, 1, '{{1}}', $6, $7, 'private', $8, $9,
                       $10, $11)
               RETURNING {ARTIFACT_COLUMNS}"#,
        )))
        .bind(&fork.artifact_id)
        .bind(&fork.task_id)
        .bind(&fork.slug)
        .bind(&fork.title)
        .bind(&fork.created_by)
        .bind(fork.data.accepts_data)
        .bind(fork.data.rules.as_ref().map(sqlx::types::Json))
        .bind(&fork.source_artifact_id)
        .bind(fork.source_version)
        .bind(&fork.label.writer_task_id)
        .bind(&fork.label.sealed_profile)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            r#"INSERT INTO record_collections
                   (collection_id, scope_kind, scope_id, name, artifact_id, created_by_task_id,
                    created_by_user_id)
               VALUES ($1, 'artifact', $1, '', $1, $2, $3)"#,
        )
        .bind(&fork.artifact_id)
        .bind(&fork.task_id)
        .bind(&fork.created_by)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"INSERT INTO task_artifact_versions (artifact_id, version, turn_number)
               VALUES ($1, 1, (SELECT MAX(turn_number) FROM task_turns WHERE task_id = $2))"#,
        )
        .bind(&fork.artifact_id)
        .bind(&fork.task_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }
}

/// The `artifact_shown` event for `shown`, in the Task's latest turn. Its id is
/// derived from the version, so a version is shown once.
async fn shown_event(
    tx: &mut PgConnection,
    task_id: &str,
    shown: &ArtifactShown,
) -> Result<InsertTaskEvent, sqlx::Error> {
    let turn_number: Option<i32> =
        sqlx::query_scalar("SELECT MAX(turn_number) FROM task_turns WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
    let name = format!("artifact_shown:{}:v{}", shown.artifact_id, shown.version);
    Ok(InsertTaskEvent {
        event_id: Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes()).to_string(),
        task_id: task_id.to_string(),
        event_type: EventType::Task.as_str().to_string(),
        sub_type: TaskSubType::ArtifactShown.as_str().to_string(),
        is_error: false,
        agent_profile: None,
        turn_number,
        payload: serde_json::to_value(shown).unwrap_or_default(),
        timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
}

/// Resolves the unresolved labels of the Artifacts on the Task `task_id` to
/// `profile`, and returns how many.
pub(crate) async fn label_written_by(
    conn: &mut sqlx::PgConnection,
    task_id: &str,
    profile: Option<&str>,
) -> Result<u64, sqlx::Error> {
    let labelled = sqlx::query(
        "UPDATE task_artifacts SET sealed_profile = $2, \
             writer_task_id = COALESCE(writer_task_id, $1) \
         WHERE sealed_profile = '' AND task_id = $1",
    )
    .bind(task_id)
    .bind(profile)
    .execute(conn)
    .await?;
    Ok(labelled.rows_affected())
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_db_tests.rs"]
mod dao_db_tests;
