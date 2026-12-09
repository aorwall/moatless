//! PostgreSQL tests for the task relation store.

use sqlx::PgPool;

use super::{PgTaskRelationDao, TaskRelationDao};
use crate::task::relations::{TaskRelation, TaskRelationType};
use crate::task::test_support::seed_bare_task;

fn edge(from: &str, to: &str, kind: TaskRelationType) -> TaskRelation {
    TaskRelation {
        id: format!("{from}->{to}"),
        from_task_id: from.into(),
        to_task_id: to.into(),
        relation_type: kind,
        context: serde_json::json!({}),
        created_at: chrono::Utc::now(),
    }
}

#[sqlx::test]
async fn only_open_created_by_children_are_counted(pool: PgPool) {
    let dao = PgTaskRelationDao(pool.clone());
    for (task, status) in [
        ("parent", "open"),
        ("child-open", "open"),
        ("child-closed", "closed"),
        ("fork", "open"),
        ("peer", "open"),
    ] {
        seed_bare_task(&pool, task, status).await;
    }
    for (from, kind) in [
        ("child-open", TaskRelationType::CreatedBy),
        ("child-closed", TaskRelationType::CreatedBy),
        ("fork", TaskRelationType::ForkedFrom),
        ("peer", TaskRelationType::RelatedTo),
    ] {
        dao.insert(&edge(from, "parent", kind))
            .await
            .expect("insert");
    }
    assert_eq!(dao.count_open_children("parent").await.expect("count"), 1);
}
