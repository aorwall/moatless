//! PostgreSQL tests for the viewer's thread groups on `task_follows`.

use sqlx::PgPool;
use uuid::Uuid;

use crate::task::dao::{TaskDao, store_over};
use crate::task::group::{GroupChange, GroupExpectation, TaskGroup};
use crate::task::test_support::{make_task_row, seed_task};
use moatless_workspaces::test_support::make_repository_row;

/// A person with `threadGroupsEnabled` saved as `enabled`, and their id.
async fn seed_user(pool: &PgPool, enabled: bool) -> String {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO users (id, login, email, provider, created_at, last_login_at, settings)
           VALUES ($1, $2, $3, 'github', now(), now(), $4)"#,
    )
    .bind(id)
    .bind(format!("user-{id}"))
    .bind(format!("{id}@example.com"))
    .bind(serde_json::json!({ "t3": { "threadGroupsEnabled": enabled } }))
    .execute(pool)
    .await
    .expect("seed user");
    id.to_string()
}

/// Tasks `ids`, created by and followed by `user`, each titled after its id.
async fn seed_followed(pool: &PgPool, user: &str, ids: &[&str]) {
    moatless_workspaces::compose::seed_repository(pool, &make_repository_row("repo-1", user))
        .await
        .expect("seed repo");
    for id in ids {
        let mut row = make_task_row(id, user);
        row.name = Some(format!("Title of {id}"));
        seed_task(pool, &row).await.expect("seed task");
        store_over(pool).follow_task(user, id).await.unwrap();
    }
}

async fn stored(pool: &PgPool, user: &str, task_id: &str) -> Option<(String, String)> {
    let (id, name): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT group_id, group_name FROM task_follows WHERE user_id = $1 AND task_id = $2",
    )
    .bind(user)
    .bind(task_id)
    .fetch_one(pool)
    .await
    .unwrap();
    Some((id?, name?))
}

fn group(id: &str, name: &str) -> TaskGroup {
    TaskGroup::new(id, name).unwrap()
}

#[sqlx::test]
async fn a_group_is_set_changed_and_cleared_on_the_viewers_follow(pool: PgPool) {
    let user = seed_user(&pool, true).await;
    seed_followed(&pool, &user, &["task-a"]).await;
    let dao = store_over(&pool);
    let billing = group("g-1", "Billing");

    let set = dao.set_task_group(
        &user,
        "task-a",
        Some(billing.clone()),
        GroupExpectation::Was(None),
    );
    assert_eq!(set.await.unwrap(), GroupChange::Changed);
    assert_eq!(
        stored(&pool, &user, "task-a").await,
        Some(("g-1".into(), "Billing".into()))
    );
    let again = dao.set_task_group(
        &user,
        "task-a",
        Some(billing.clone()),
        GroupExpectation::Any,
    );
    assert_eq!(again.await.unwrap(), GroupChange::Unchanged);

    let renamed = group("g-1", "Billing export");
    let rename = dao.set_task_group(
        &user,
        "task-a",
        Some(renamed),
        GroupExpectation::Was(Some(billing.clone())),
    );
    assert_eq!(rename.await.unwrap(), GroupChange::Changed);

    let clear = dao.set_task_group(&user, "task-a", None, GroupExpectation::Any);
    assert_eq!(clear.await.unwrap(), GroupChange::Changed);
    assert_eq!(stored(&pool, &user, "task-a").await, None);
}

#[sqlx::test]
async fn a_stale_expected_group_leaves_the_task_as_it_is(pool: PgPool) {
    let user = seed_user(&pool, true).await;
    seed_followed(&pool, &user, &["task-a"]).await;
    let dao = store_over(&pool);
    let docs = group("g-2", "Docs");
    dao.set_task_group(&user, "task-a", Some(docs.clone()), GroupExpectation::Any)
        .await
        .unwrap();

    let stale = dao.set_task_group(&user, "task-a", None, GroupExpectation::Was(None));
    assert_eq!(stale.await.unwrap(), GroupChange::Conflict);
    let renamed_meanwhile = group("g-2", "Old name");
    let stale = dao.set_task_group(
        &user,
        "task-a",
        None,
        GroupExpectation::Was(Some(renamed_meanwhile)),
    );
    assert_eq!(stale.await.unwrap(), GroupChange::Conflict);
    assert_eq!(
        stored(&pool, &user, "task-a").await,
        Some(("g-2".into(), "Docs".into()))
    );
}

#[sqlx::test]
async fn nothing_is_written_while_the_setting_is_off_or_unfollowed(pool: PgPool) {
    let off = seed_user(&pool, false).await;
    seed_followed(&pool, &off, &["task-a"]).await;
    let dao = store_over(&pool);
    let docs = group("g-2", "Docs");

    let refused = dao.set_task_group(&off, "task-a", Some(docs.clone()), GroupExpectation::Any);
    assert_eq!(refused.await.unwrap(), GroupChange::Disabled);
    assert_eq!(stored(&pool, &off, "task-a").await, None);

    let on = seed_user(&pool, true).await;
    let unfollowed = dao.set_task_group(&on, "task-a", Some(docs.clone()), GroupExpectation::Any);
    assert_eq!(unfollowed.await.unwrap(), GroupChange::NotFollowed);
}

#[sqlx::test]
async fn children_of_an_ungrouped_parent_share_one_group_named_after_it(pool: PgPool) {
    let user = seed_user(&pool, true).await;
    seed_followed(&pool, &user, &["parent", "child-1", "child-2"]).await;
    let dao = store_over(&pool);

    let first = dao
        .group_with_parent(&user, "child-1", "parent")
        .await
        .unwrap();
    let first = first.expect("a group made for the parent");
    assert_eq!(first.name(), "Title of parent");
    let second = dao
        .group_with_parent(&user, "child-2", "parent")
        .await
        .unwrap();
    assert_eq!(second.as_ref(), Some(&first));
    for task in ["parent", "child-1", "child-2"] {
        assert_eq!(
            stored(&pool, &user, task).await,
            Some((first.id().to_string(), first.name().to_string())),
            "{task}"
        );
    }
}

#[sqlx::test]
async fn a_child_joins_its_parents_group_and_a_grouped_child_keeps_its_own(pool: PgPool) {
    let user = seed_user(&pool, true).await;
    seed_followed(&pool, &user, &["parent", "child", "elsewhere"]).await;
    let dao = store_over(&pool);
    let billing = group("g-1", "Billing");
    let docs = group("g-2", "Docs");
    dao.set_task_group(
        &user,
        "parent",
        Some(billing.clone()),
        GroupExpectation::Any,
    )
    .await
    .unwrap();
    dao.set_task_group(
        &user,
        "elsewhere",
        Some(docs.clone()),
        GroupExpectation::Any,
    )
    .await
    .unwrap();

    let joined = dao
        .group_with_parent(&user, "child", "parent")
        .await
        .unwrap();
    assert_eq!(joined, Some(billing));
    assert_eq!(
        dao.group_with_parent(&user, "elsewhere", "parent")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        stored(&pool, &user, "elsewhere").await,
        Some(("g-2".into(), "Docs".into()))
    );
}

/// No group of one: a parent stays ungrouped when its child cannot join.
#[sqlx::test]
async fn a_parent_is_not_grouped_when_its_child_cannot_join(pool: PgPool) {
    let user = seed_user(&pool, true).await;
    seed_followed(&pool, &user, &["parent"]).await;
    let dao = store_over(&pool);
    let unfollowed = dao.group_with_parent(&user, "not-followed", "parent").await;
    assert_eq!(unfollowed.unwrap(), None);
    assert_eq!(stored(&pool, &user, "parent").await, None);

    let off = seed_user(&pool, false).await;
    seed_task(&pool, &make_task_row("off-parent", &off))
        .await
        .unwrap();
    seed_task(&pool, &make_task_row("off-child", &off))
        .await
        .unwrap();
    for task in ["off-parent", "off-child"] {
        dao.follow_task(&off, task).await.unwrap();
    }
    let disabled = dao.group_with_parent(&off, "off-child", "off-parent").await;
    assert_eq!(disabled.unwrap(), None);
    assert_eq!(stored(&pool, &off, "off-parent").await, None);
}
