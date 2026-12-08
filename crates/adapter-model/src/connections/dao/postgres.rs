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
}
