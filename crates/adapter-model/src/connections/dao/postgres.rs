//! PostgreSQL persistence for what names a connection id.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use moatless_types::store::StoreError;

pub(crate) struct PgConnectionEventDao(PgPool);

/// One `adapter_connection_events` row.
pub(crate) struct StoredEvent {
    pub connection_id: String,
    pub subject_key: String,
    pub external_id: String,
    pub received_at: DateTime<Utc>,
}

impl PgConnectionEventDao {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self(pool)
    }

    /// Record that `connection_id` delivered `event_type` for `subject_key`,
    /// replacing the previous record of that pair.
    pub(crate) async fn record_event(
        &self,
        connection_id: &str,
        event_type: &str,
        subject_key: &str,
        external_id: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO adapter_connection_events \
               (connection_id, event_type, subject_key, external_id, received_at) \
             VALUES ($1, $2, $3, $4, now()) \
             ON CONFLICT (connection_id, event_type, subject_key) DO UPDATE \
               SET external_id = EXCLUDED.external_id, received_at = EXCLUDED.received_at",
        )
        .bind(connection_id)
        .bind(event_type)
        .bind(subject_key)
        .bind(external_id)
        .execute(&self.0)
        .await
        .map_err(|e| {
            StoreError::with_source(
                format!("record {event_type} for {subject_key} on connection {connection_id}"),
                e,
            )
        })?;
        Ok(())
    }

    /// Every `event_type` any connection delivered at or after `since`.
    pub(crate) async fn events_since(
        &self,
        event_type: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<StoredEvent>, StoreError> {
        let rows: Vec<(String, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT connection_id, subject_key, external_id, received_at \
             FROM adapter_connection_events \
             WHERE event_type = $1 AND received_at >= $2",
        )
        .bind(event_type)
        .bind(since)
        .fetch_all(&self.0)
        .await
        .map_err(|e| StoreError::with_source(format!("list {event_type} events"), e))?;
        Ok(rows
            .into_iter()
            .map(
                |(connection_id, subject_key, external_id, received_at)| StoredEvent {
                    connection_id,
                    subject_key,
                    external_id,
                    received_at,
                },
            )
            .collect())
    }

    /// Rewrites `previous` to `key` in `adapter_connection_events`, in one
    /// transaction. Idempotent: a second run matches no row.
    ///
    /// An event already recorded under `key` wins over the same pair under
    /// `previous`, which is deleted rather than violating the primary key.
    pub(crate) async fn rename(&self, previous: &str, key: &str) -> Result<u64, StoreError> {
        let context = || format!("rewrite connection id {previous} to {key}");
        let mut tx = self
            .0
            .begin()
            .await
            .map_err(|e| StoreError::with_source(context(), e))?;
        let mut renamed = 0;
        for sql in [
            "UPDATE adapter_connection_events old SET connection_id = $2 \
             WHERE old.connection_id = $1 AND NOT EXISTS ( \
               SELECT 1 FROM adapter_connection_events new \
               WHERE new.connection_id = $2 AND new.event_type = old.event_type \
                 AND new.subject_key = old.subject_key)",
            "DELETE FROM adapter_connection_events WHERE connection_id = $1",
        ] {
            renamed += sqlx::query(sql)
                .bind(previous)
                .bind(key)
                .execute(&mut *tx)
                .await
                .map_err(|e| StoreError::with_source(context(), e))?
                .rows_affected();
        }
        tx.commit()
            .await
            .map_err(|e| StoreError::with_source(context(), e))?;
        Ok(renamed)
    }
}

#[cfg(all(test, feature = "db-tests"))]
mod tests {
    use sqlx::PgPool;

    use super::PgConnectionEventDao;

    const PUSH: &str = "default_branch_push";

    async fn events(pool: &PgPool) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT connection_id, subject_key, external_id FROM adapter_connection_events \
             ORDER BY connection_id, subject_key",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn row(id: &str, subject: &str, external: &str) -> (String, String, String) {
        (id.into(), subject.into(), external.into())
    }

    #[sqlx::test]
    async fn a_rename_keeps_the_event_already_under_the_key_and_runs_once(pool: PgPool) {
        let dao = PgConnectionEventDao::new(pool.clone());
        dao.record_event("pc_old", PUSH, "acme/api", "sha-old-api")
            .await
            .unwrap();
        dao.record_event("pc_old", PUSH, "acme/web", "sha-old-web")
            .await
            .unwrap();
        dao.record_event("github", PUSH, "acme/api", "sha-new-api")
            .await
            .unwrap();

        assert!(dao.rename("pc_old", "github").await.unwrap() > 0);
        assert_eq!(dao.rename("pc_old", "github").await.unwrap(), 0);

        assert_eq!(
            events(&pool).await,
            [
                row("github", "acme/api", "sha-new-api"),
                row("github", "acme/web", "sha-old-web"),
            ]
        );
    }
}
