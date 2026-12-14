//! PostgreSQL tests for a Sandbox's reach on the Task queries.

use moatless_types::access_control::{Clearance, Isolation, SandboxClearance, ScopeContext};

use sqlx::PgPool;

use crate::task::dao::{TaskDao, store_over};
use crate::task::models::{TaskFilter, TaskPatch, TaskStatus, Visibility};
use crate::task::test_support::{
    find_task, list_tasks, make_task_row, patch_task, remove_task, seed_task, set_status_if_open,
};

const OWNER: &str = "user-1";

/// `task-sealed`, its child `task-child`, and `task-open`, all [`OWNER`]'s
/// and Sealed on `staging`, which no [`sandbox_reaching`] reads past its reach.
async fn seed(pool: &PgPool) {
    for task_id in ["task-sealed", "task-child", "task-open"] {
        seed_task(pool, &make_task_row(task_id, OWNER))
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE tasks SET access = jsonb_build_object('version', 1, 'levers', '{}'::jsonb, \
         'profile', 'staging', 'sealed', '{}'::jsonb)",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// The owner's Sandbox on `task-sealed`, reaching `reach`.
fn sandbox_reaching(reach: &[&str], enforced: bool) -> ScopeContext {
    ScopeContext::user(OWNER).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx-sealed".to_string(),
        isolation: Isolation::Sealed {
            profile: "prod".to_string(),
        },
        reach: Some(reach.iter().map(|t| (*t).to_string()).collect()),
        feedback_handle: false,
        handles_all_feedback: false,
        enforced,
        trusted_senders: Default::default(),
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
async fn an_enforced_clearance_reads_no_task_beyond_its_reach_and_isolation(pool: PgPool) {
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

const OTHER: &str = "user-2";

/// `task-own` is [`OWNER`]'s; every other Task is [`OTHER`]'s and visible to
/// the team, but `task-private`. `task-prod` and `task-staging` are Sealed on
/// those profiles, `task-uncompiled` has no access, and the rest are Trusted.
async fn seed_isolations(pool: &PgPool) {
    use moatless_access::{Profile, TaskAccess};
    let trusted = TaskAccess::open().to_stored();
    let sealed = |name| {
        TaskAccess::of_profile(Some(Profile {
            name,
            sealed: true,
            source_control: Some(&[]),
        }))
        .to_stored()
    };
    let (prod, staging) = (sealed("prod"), sealed("staging"));
    for (task_id, owner, visibility, access) in [
        ("task-own", OWNER, Visibility::Private, Some(&trusted)),
        ("task-team", OTHER, Visibility::Public, Some(&trusted)),
        ("task-private", OTHER, Visibility::Private, Some(&trusted)),
        ("task-prod", OTHER, Visibility::Public, Some(&prod)),
        ("task-staging", OTHER, Visibility::Public, Some(&staging)),
        ("task-uncompiled", OTHER, Visibility::Public, None),
    ] {
        let mut row = make_task_row(task_id, owner);
        row.visibility = visibility;
        seed_task(pool, &row).await.unwrap();
        sqlx::query("UPDATE tasks SET access = $2 WHERE task_id = $1")
            .bind(task_id)
            .bind(access)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// [`OWNER`]'s enforced Sandbox on `task-own`, isolated as `isolation`.
fn isolated_sandbox(isolation: Isolation) -> ScopeContext {
    ScopeContext::user(OWNER).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "task-own".to_string(),
        isolation,
        reach: Some(std::sync::Arc::from(vec!["task-own".to_string()])),
        feedback_handle: false,
        handles_all_feedback: false,
        enforced: true,
        trusted_senders: Default::default(),
    }))
}

#[sqlx::test]
async fn a_sandbox_reads_what_its_owner_sees_within_its_isolation(pool: PgPool) {
    seed_isolations(&pool).await;
    let prod = Isolation::Sealed {
        profile: "prod".to_string(),
    };
    for (isolation, read) in [
        (Isolation::Trusted, &["task-own", "task-team"][..]),
        (prod, &["task-own", "task-prod", "task-team"][..]),
        (Isolation::Unknown, &["task-own"][..]),
    ] {
        let ctx = isolated_sandbox(isolation.clone());
        assert_eq!(listed(&pool, ctx.clone()).await, read, "{isolation:?}");
        for task_id in [
            "task-team",
            "task-private",
            "task-prod",
            "task-staging",
            "task-uncompiled",
        ] {
            let found = find_task(&pool, task_id, &ctx).await.unwrap().is_some();
            let status = store_over(&pool)
                .find_readable_status(task_id, &ctx)
                .await
                .unwrap();
            let admitted = read.contains(&task_id);
            assert_eq!(found, admitted, "{task_id} as {isolation:?}");
            assert_eq!(status.is_some(), admitted, "{task_id} as {isolation:?}");
        }
    }
}

#[sqlx::test]
async fn reading_past_the_reach_widens_no_write(pool: PgPool) {
    seed_isolations(&pool).await;
    let ctx = isolated_sandbox(Isolation::Trusted);
    let rename = TaskPatch {
        name: Some("renamed".to_string()),
        ..TaskPatch::default()
    };
    assert!(!patch_task(&pool, "task-team", &rename, &ctx).await.unwrap());
    assert!(
        store_over(&pool)
            .find_written_by_id("task-team", &ctx)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test]
async fn a_sandbox_was_created_by_each_task_up_its_chain_alone(pool: PgPool) {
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
    for ancestor in ["task-child", "task-sealed"] {
        assert!(
            dao.created_sandbox(ancestor, "task-grandchild")
                .await
                .unwrap(),
            "{ancestor}"
        );
    }
    assert!(
        !dao.created_sandbox("task-grandchild", "task-sealed")
            .await
            .unwrap()
    );
    assert!(
        !dao.created_sandbox("task-open", "task-grandchild")
            .await
            .unwrap()
    );
}
