//! The queries that resolve unresolved record labels across the labelled
//! tables.

use moatless_core::db::DbPool;
use sqlx::{PgConnection, Postgres, Transaction};

use crate::record_access::{UnresolvedRecord, UnresolvedWriter};
use crate::{artifact, collection, feedback, memory};

/// How long one backfill statement may run: each scans a labelled table for
/// `''`, and a replica serves while it runs.
const STATEMENT_TIMEOUT: &str = "30s";

async fn bounded(pool: &DbPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(STATEMENT_TIMEOUT)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

pub(super) async fn unresolved_writers(
    pool: &DbPool,
) -> Result<Vec<UnresolvedWriter>, sqlx::Error> {
    let mut tx = bounded(pool).await?;
    let writers = sqlx::query_as::<_, UnresolvedWriter>(
        "SELECT t.task_id, t.workspace_id, t.access FROM tasks t WHERE t.task_id IN ( \
             SELECT COALESCE(updated_by_task_id, created_by_task_id) FROM memory_entries \
              WHERE sealed_profile = '' \
             UNION SELECT task_id FROM feedback WHERE sealed_profile = '' \
             UNION SELECT task_id FROM task_artifacts WHERE sealed_profile = '' \
             UNION SELECT COALESCE(r.writer_task_id, c.created_by_task_id) \
               FROM collection_records r \
               JOIN record_collections c ON c.collection_id = r.collection_id \
              WHERE r.sealed_profile = '' AND c.artifact_id IS NULL \
                AND (r.writer_task_id IS NOT NULL \
                     OR c.scope_kind IN ('task', 'workspace'))) \
         ORDER BY t.task_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(writers)
}

pub(super) async fn label_written_by(
    pool: &DbPool,
    task_id: &str,
    profile: Option<&str>,
) -> Result<u64, sqlx::Error> {
    let mut tx = bounded(pool).await?;
    let conn: &mut PgConnection = &mut tx;
    let labelled = memory::dao::label_written_by(conn, task_id, profile).await?
        + feedback::dao::label_written_by(conn, task_id, profile).await?
        + artifact::dao::label_written_by(conn, task_id, profile).await?
        + collection::dao::label_written_by(conn, task_id, profile).await?;
    tx.commit().await?;
    Ok(labelled)
}

pub(super) async fn label_page_records(pool: &DbPool) -> Result<u64, sqlx::Error> {
    let mut tx = bounded(pool).await?;
    let labelled = collection::dao::label_from_artifacts(&mut tx).await?;
    tx.commit().await?;
    Ok(labelled)
}

pub(super) async fn count_unresolved(pool: &DbPool) -> Result<i64, sqlx::Error> {
    let mut tx = bounded(pool).await?;
    let count = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM memory_entries WHERE sealed_profile = '') \
              + (SELECT count(*) FROM feedback WHERE sealed_profile = '') \
              + (SELECT count(*) FROM task_artifacts WHERE sealed_profile = '') \
              + (SELECT count(*) FROM collection_records WHERE sealed_profile = '')",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(count)
}

pub(super) async fn unresolved_records(
    pool: &DbPool,
    limit: i64,
) -> Result<Vec<UnresolvedRecord>, sqlx::Error> {
    let mut tx = bounded(pool).await?;
    let records = sqlx::query_as::<_, UnresolvedRecord>(
        "SELECT 'memory_entries' AS table_name, entry_id AS id, scope_kind, scope_id, \
                key AS name FROM memory_entries WHERE sealed_profile = '' \
         UNION ALL SELECT 'feedback', feedback_id, 'task', task_id, '' \
           FROM feedback WHERE sealed_profile = '' \
         UNION ALL SELECT 'task_artifacts', artifact_id, 'task', task_id, '' \
           FROM task_artifacts WHERE sealed_profile = '' \
         UNION ALL SELECT 'collection_records', r.collection_id || '/' || r.key, \
                c.scope_kind, c.scope_id, c.name \
           FROM collection_records r \
           JOIN record_collections c ON c.collection_id = r.collection_id \
          WHERE r.sealed_profile = '' \
         ORDER BY 1, 2 LIMIT $1",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(records)
}
