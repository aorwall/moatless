//! Task relation persistence and parent lookup SQL.

use super::relations::{TaskRelation, TaskRelationType};
use async_trait::async_trait;
use moatless_core::db::DbPool;
use sqlx::{AssertSqlSafe, PgConnection};

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub(crate) trait TaskRelationDao: Send + Sync {
    /// Insert a relation. `ON CONFLICT (from, to, relation_type) DO NOTHING`.
    /// A new parent edge is recorded on the listing feed as a change to the
    /// child, which `record_change` records for its parent too.
    async fn insert(&self, row: &TaskRelation) -> Result<(), sqlx::Error>;

    /// All relations originating from `from_task_id`.
    async fn list_outgoing(&self, from_task_id: &str) -> Result<Vec<TaskRelation>, sqlx::Error>;

    /// All relations pointing at `to_task_id`, optionally filtered by type.
    async fn list_incoming(
        &self,
        to_task_id: &str,
        kind: Option<TaskRelationType>,
    ) -> Result<Vec<TaskRelation>, sqlx::Error>;

    /// The single parent of `from_task_id`, if any — the `created_by` task that
    /// spawned it or the `forked_from` task it was branched off. The returned
    /// row's `relation_type` says which.
    async fn find_parent(&self, from_task_id: &str) -> Result<Option<TaskRelation>, sqlx::Error>;

    /// The `created_by` children of `to_task_id` that are not closed.
    async fn count_open_children(&self, to_task_id: &str) -> Result<i64, sqlx::Error>;
}

pub(crate) struct PgTaskRelationDao(pub(crate) DbPool);

const TASK_RELATION_SELECT: &str = r#"
    SELECT id, from_task_id, to_task_id, relation_type, context, created_at
    FROM task_relations
"#;

#[async_trait]
impl TaskRelationDao for PgTaskRelationDao {
    async fn insert(&self, row: &TaskRelation) -> Result<(), sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let inserted = sqlx::query(
            r#"INSERT INTO task_relations
                   (id, from_task_id, to_task_id, relation_type, context, created_at)
               VALUES ($1, $2, $3, $4, $5, $6)
               ON CONFLICT (from_task_id, to_task_id, relation_type) DO NOTHING"#,
        )
        .bind(&row.id)
        .bind(&row.from_task_id)
        .bind(&row.to_task_id)
        .bind(row.relation_type.as_str())
        .bind(&row.context)
        .bind(row.created_at)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted > 0 && row.relation_type.is_parent() {
            // Last, per `record_change`'s rule.
            moatless_core::change_feed::listing::record_change(&mut tx, &row.from_task_id).await?;
        }
        tx.commit().await
    }

    async fn list_outgoing(&self, from_task_id: &str) -> Result<Vec<TaskRelation>, sqlx::Error> {
        sqlx::query_as::<_, TaskRelation>(AssertSqlSafe(format!(
            "{TASK_RELATION_SELECT} WHERE from_task_id = $1 ORDER BY created_at ASC"
        )))
        .bind(from_task_id)
        .fetch_all(&self.0)
        .await
    }

    async fn list_incoming(
        &self,
        to_task_id: &str,
        kind: Option<TaskRelationType>,
    ) -> Result<Vec<TaskRelation>, sqlx::Error> {
        let sql = format!(
            "{TASK_RELATION_SELECT} WHERE to_task_id = $1 \
              AND ($2::text IS NULL OR relation_type = $2) \
            ORDER BY created_at ASC"
        );
        sqlx::query_as::<_, TaskRelation>(AssertSqlSafe(sql))
            .bind(to_task_id)
            .bind(kind.map(TaskRelationType::as_str))
            .fetch_all(&self.0)
            .await
    }

    async fn find_parent(&self, from_task_id: &str) -> Result<Option<TaskRelation>, sqlx::Error> {
        sqlx::query_as::<_, TaskRelation>(AssertSqlSafe(format!(
            "{TASK_RELATION_SELECT} WHERE from_task_id = $1 AND relation_type = ANY($2) \
            ORDER BY created_at ASC LIMIT 1"
        )))
        .bind(from_task_id)
        .bind(&TaskRelationType::PARENT_WIRE[..])
        .fetch_optional(&self.0)
        .await
    }

    async fn count_open_children(&self, to_task_id: &str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_relations r JOIN tasks t ON t.task_id = r.from_task_id \
             WHERE r.to_task_id = $1 AND r.relation_type = $2 AND t.status <> $3",
        )
        .bind(to_task_id)
        .bind(TaskRelationType::CreatedBy.as_str())
        .bind(moatless_types::task::TaskStatus::Closed.as_str())
        .fetch_one(&self.0)
        .await
    }
}

/// The tasks `from_task_id` is a child of. A delete reads them first: the
/// `task_relations` cascade drops these edges with the child, so the listing
/// feed can no longer reach the parent through them.
pub(crate) async fn parent_ids(
    tx: &mut PgConnection,
    from_task_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT to_task_id FROM task_relations \
         WHERE from_task_id = $1 AND relation_type = ANY($2)",
    )
    .bind(from_task_id)
    .bind(&TaskRelationType::PARENT_WIRE[..])
    .fetch_all(tx)
    .await
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "relations_dao_db_tests.rs"]
mod relations_dao_db_tests;
