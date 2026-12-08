//! PostgreSQL tests for a Sandbox's reach on the Task queries.

use moatless_types::access_control::{Clearance, Isolation, SandboxClearance, ScopeContext};
use sqlx::PgPool;

use crate::task::dao::{TaskDao, store_over};
use crate::task::models::{TaskFilter, TaskPatch, TaskStatus};
use crate::task::test_support::{
    find_task, list_tasks, make_task_row, patch_task, remove_task, seed_task, set_status_if_open,
};

const OWNER: &str = "user-1";

/// `task-sealed`, its child `task-child`, and `task-open`, all [`OWNER`]'s.
async fn seed(pool: &PgPool) {
    for task_id in ["task-sealed", "task-child", "task-open"] {
        seed_task(pool, &make_task_row(task_id, OWNER))
            .await
            .unwrap();
    }
}

/// The owner's Sandbox on `task-sealed`, reaching `reach`.
fn sandbox_reaching(reach: &[&str], enforced: bool) -> ScopeContext {
    ScopeContext::user(OWNER).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx-sealed".to_string(),
        isolation: Isolation::Sealed {
            profile: "prod".to_string(),
        },
        reach: Some(reach.iter().map(|t| (*t).to_string()).collect()),
        feedback_read: false,
        enforced,
    }))
}

/// The owner's Sandbox on `task-sealed`, which reads only its own task.
fn sealed_sandbox(enforced: bool) -> ScopeContext {
    sandbox_reaching(&["task-sealed"], enforced)
}

fn filter(scope: ScopeContext) -> TaskFilter {
    TaskFilter {
        scope,
        limit: 50,
        offset: 0,
        status: None,
        exclude_status: None,
        repository_id: None,
        created_by: None,
        tag: None,
        parent_task_id: None,
        followed_by: None,
    }
}

async fn listed(pool: &PgPool, scope: ScopeContext) -> Vec<String> {
    let (rows, _) = list_tasks(pool, &filter(scope)).await.unwrap();
    let mut ids: Vec<String> = rows.into_iter().map(|t| t.task_id).collect();
    ids.sort();
    ids
}

#[sqlx::test]
async fn an_enforced_sealed_clearance_lists_only_the_sealed_task(pool: PgPool) {
    seed(&pool).await;
    assert_eq!(listed(&pool, sealed_sandbox(true)).await, ["task-sealed"]);
}

#[sqlx::test]
async fn a_log_only_clearance_and_a_person_list_every_owned_task(pool: PgPool) {
    seed(&pool).await;
    let every = ["task-child", "task-open", "task-sealed"];
    assert_eq!(listed(&pool, sealed_sandbox(false)).await, every);
    assert_eq!(listed(&pool, ScopeContext::user(OWNER)).await, every);
}

#[sqlx::test]
async fn an_enforced_clearance_reads_no_task_beyond_its_reach(pool: PgPool) {
    seed(&pool).await;
    let ctx = sealed_sandbox(true);
    assert!(
        find_task(&pool, "task-sealed", &ctx)
            .await
            .unwrap()
            .is_some()
    );
    for hidden in ["task-open", "task-child"] {
        assert!(
            find_task(&pool, hidden, &ctx).await.unwrap().is_none(),
            "{hidden}"
        );
        let status = store_over(&pool)
            .find_readable_status(hidden, &ctx)
            .await
            .unwrap();
        assert_eq!(status, None, "{hidden}");
    }
}

#[sqlx::test]
async fn an_admin_driver_passes_the_audience_but_not_the_reach(pool: PgPool) {
    seed(&pool).await;
    let mut ctx = sealed_sandbox(true);
    ctx.is_admin = true;
    assert!(find_task(&pool, "task-open", &ctx).await.unwrap().is_none());
}

#[sqlx::test]
async fn an_enforced_clearance_writes_no_task_beyond_its_reach(pool: PgPool) {
    seed(&pool).await;
    let ctx = sealed_sandbox(true);
    let rename = || TaskPatch {
        name: Some("renamed".to_string()),
        ..TaskPatch::default()
    };
    assert!(
        !patch_task(&pool, "task-open", &rename(), &ctx)
            .await
            .unwrap()
    );
    assert!(
        !set_status_if_open(&pool, "task-open", TaskStatus::Closed, &ctx)
            .await
            .unwrap()
    );
    assert!(!remove_task(&pool, "task-open", &ctx).await.unwrap());
    assert!(
        patch_task(&pool, "task-sealed", &rename(), &ctx)
            .await
            .unwrap()
    );
}

#[sqlx::test]
async fn a_log_only_clearance_writes_what_it_would_hide(pool: PgPool) {
    seed(&pool).await;
    let patch = TaskPatch {
        name: Some("renamed".to_string()),
        ..TaskPatch::default()
    };
    assert!(
        patch_task(&pool, "task-open", &patch, &sealed_sandbox(false))
            .await
            .unwrap()
    );
}

#[sqlx::test]
async fn a_tree_reach_lists_the_task_and_its_descendants(pool: PgPool) {
    seed(&pool).await;
    let ctx = sandbox_reaching(&["task-sealed", "task-child"], true);
    assert_eq!(listed(&pool, ctx).await, ["task-child", "task-sealed"]);
}

#[sqlx::test]
async fn a_tree_reaches_every_task_the_sandbox_created_and_a_task_reach_none(pool: PgPool) {
    seed(&pool).await;
    seed_task(&pool, &make_task_row("task-grandchild", OWNER))
        .await
        .unwrap();
    for (id, child, parent) in [
        ("rel-1", "task-child", "task-sealed"),
        ("rel-2", "task-grandchild", "task-child"),
    ] {
        sqlx::query(
            "INSERT INTO task_relations (id, from_task_id, to_task_id, relation_type)
             VALUES ($1, $2, $3, 'created_by')",
        )
        .bind(id)
        .bind(child)
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
    }
    let dao = store_over(&pool);
    // A Sandbox whose id is its founding task's, as a task's own Sandbox is.
    assert_eq!(
        dao.sandbox_members("task-sealed", false).await.unwrap(),
        ["task-sealed"]
    );
    assert_eq!(
        dao.sandbox_members("task-sealed", true).await.unwrap(),
        ["task-child", "task-grandchild", "task-sealed"]
    );
}
