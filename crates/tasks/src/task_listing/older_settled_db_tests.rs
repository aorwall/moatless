//! The older settled Tasks against a real database: what a trimmed listing
//! leaves out, what a page and a family answer, and who may read either.

use chrono::{DateTime, Duration, Utc};
use moatless_types::access_control::ScopeContext;
use moatless_types::task::Visibility;
use sqlx::PgPool;

use super::{ListedTask, OlderSettledCount, OlderSettledQuery, TaskListing};
use crate::task::test_support::{
    follow_task, make_task_row, seed_task, settle_task, snooze_task, unfollow_task,
};

const VIEWER: &str = "11111111-1111-1111-1111-111111111111";
const STRANGER: &str = "22222222-2222-2222-2222-222222222222";
/// How many settled Tasks a trimmed listing keeps.
const KEPT: i64 = 25;

fn viewer() -> ScopeContext {
    ScopeContext::user(VIEWER.to_string())
}

fn listing(pool: &PgPool) -> TaskListing {
    TaskListing::new(pool.clone())
}

fn settled_at(minutes_ago: i64) -> DateTime<Utc> {
    "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap() - Duration::minutes(minutes_ago)
}

/// An open Task of `owner`'s in `workspace`.
async fn seed_in(pool: &PgPool, id: &str, owner: &str, workspace: &str) {
    let mut task = make_task_row(id, owner);
    task.workspace_id = Some(workspace.to_string());
    task.visibility = Visibility::Private;
    seed_task(pool, &task).await.expect("seed task");
}

/// The viewer's own Task, settled `minutes_ago`.
async fn seed_settled(pool: &PgPool, id: &str, minutes_ago: i64) {
    seed_in(pool, id, VIEWER, "ws-1").await;
    settle(pool, id, minutes_ago).await;
}

async fn settle(pool: &PgPool, id: &str, minutes_ago: i64) {
    settle_task(pool, VIEWER, id, settled_at(minutes_ago))
        .await
        .expect("settle");
}

/// The [`KEPT`] settled Tasks that push every other one past the cut.
async fn seed_newest(pool: &PgPool) {
    for n in 0..KEPT {
        seed_settled(pool, &format!("newest-{n:02}"), n).await;
    }
}

async fn relate(pool: &PgPool, from: &str, to: &str, relation: &str, side_chat: bool) {
    sqlx::query(
        "INSERT INTO task_relations (id, from_task_id, to_task_id, relation_type, context)
         VALUES ($1, $2, $3, $4, jsonb_build_object('side_chat', $5::bool))",
    )
    .bind(format!("{from}-{to}"))
    .bind(from)
    .bind(to)
    .bind(relation)
    .bind(side_chat)
    .execute(pool)
    .await
    .expect("relate");
}

fn ids(rows: &[ListedTask]) -> Vec<&str> {
    rows.iter().map(|row| row.task_id.as_str()).collect()
}

fn sorted(rows: &[ListedTask]) -> Vec<&str> {
    let mut ids = ids(rows);
    ids.sort_unstable();
    ids
}

fn before(minutes_ago: i64, after: Option<&str>) -> OlderSettledQuery {
    OlderSettledQuery {
        before: settled_at(minutes_ago),
        after_task_id: after.map(str::to_owned),
        workspace_ids: None,
        name_contains: None,
    }
}

/// Only plain older Tasks go: whatever another section, a group edit or a
/// badge reads stays, and the counts still name every older Task.
#[sqlx::test]
async fn a_trimmed_listing_leaves_out_only_the_older_tasks_nothing_else_needs(pool: PgPool) {
    seed_newest(&pool).await;
    for (n, id) in [
        "old-plain",
        "old-pinned",
        "old-grouped",
        "old-snoozed",
        "old-running",
        "old-parent-of-open",
        "old-parent-of-side-chat",
        "old-parent-of-settled",
    ]
    .into_iter()
    .enumerate()
    {
        seed_settled(&pool, id, 100 + i64::try_from(n).unwrap()).await;
    }
    sqlx::query("UPDATE task_follows SET pinned_at = now() WHERE task_id = 'old-pinned'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE task_follows SET group_id = 'g', group_name = 'G' WHERE task_id = 'old-grouped'",
    )
    .execute(&pool)
    .await
    .unwrap();
    snooze_task(
        &pool,
        VIEWER,
        "old-snoozed",
        Utc::now() + Duration::days(1),
        Utc::now(),
    )
    .await
    .unwrap();
    settle(&pool, "old-snoozed", 103).await;
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, status)
         VALUES ('old-running', 1, 'active')",
    )
    .execute(&pool)
    .await
    .unwrap();
    seed_in(&pool, "open-child", VIEWER, "ws-1").await;
    relate(
        &pool,
        "open-child",
        "old-parent-of-open",
        "created_by",
        false,
    )
    .await;
    seed_in(&pool, "side-chat", VIEWER, "ws-1").await;
    relate(
        &pool,
        "side-chat",
        "old-parent-of-side-chat",
        "forked_from",
        true,
    )
    .await;
    seed_settled(&pool, "old-child", 120).await;
    relate(
        &pool,
        "old-child",
        "old-parent-of-settled",
        "created_by",
        false,
    )
    .await;

    let (rows, older) = listing(&pool)
        .followed_without_older_settled(&viewer())
        .await
        .expect("the trimmed listing");

    assert_eq!(
        older.omitted,
        ["old-child", "old-parent-of-settled", "old-plain"]
    );
    assert_eq!(older.before, settled_at(KEPT - 1));
    assert_eq!(
        older.counts,
        [OlderSettledCount {
            workspace_id: "ws-1".to_string(),
            count: 9
        }]
    );
    let whole = listing(&pool).followed(&viewer()).await.expect("whole");
    assert_eq!(whole.len(), rows.len() + older.omitted.len());
    let rows = ids(&rows);
    assert!(older.omitted.iter().all(|id| !rows.contains(&id.as_str())));
}

/// Paging from the cut meets every older Task once, also where two settled in
/// the same millisecond, and agrees with the counts.
#[sqlx::test]
async fn pages_meet_every_older_task_once(pool: PgPool) {
    for id in ["tie-1", "tie-a", "tie-b"] {
        seed_settled(&pool, id, 10).await;
    }
    // Apart only by microseconds, which the wire does not carry.
    sqlx::query(
        "UPDATE task_follows SET settled_at = settled_at + interval '400 microseconds'
         WHERE task_id = 'tie-b'",
    )
    .execute(&pool)
    .await
    .unwrap();
    seed_settled(&pool, "older", 20).await;
    seed_settled(&pool, "newer", 5).await;
    let listing = listing(&pool);

    let mut met: Vec<String> = Vec::new();
    let mut cursor = before(5, None);
    loop {
        let page = listing.older_settled(&viewer(), &cursor, 1).await.unwrap();
        let Some(last) = page.last() else { break };
        met.push(last.task_id.clone());
        cursor.before = if last.task_id == "older" {
            settled_at(20)
        } else {
            settled_at(10)
        };
        cursor.after_task_id = Some(last.task_id.clone());
        assert!(met.len() < 10, "the cursor does not advance: {met:?}");
    }

    assert_eq!(met, ["tie-1", "tie-a", "tie-b", "older"]);
    let counts = listing
        .older_settled_counts(&viewer(), &before(5, None))
        .await
        .unwrap();
    assert_eq!(counts[0].count, 4);
}

/// A name is matched before the limit, so newer Tasks that share it cannot
/// push an older one out; `_` is an ordinary character.
#[sqlx::test]
async fn a_page_by_name_is_not_crowded_out(pool: PgPool) {
    for (id, name, minutes) in [
        ("other-1", "webhookXretry", 10),
        ("other-2", "unrelated", 11),
        ("wanted", "Fix Webhook_Retry", 12),
    ] {
        seed_settled(&pool, id, minutes).await;
        sqlx::query("UPDATE tasks SET name = $2 WHERE task_id = $1")
            .bind(id)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
    }
    let mut named = before(0, None);
    named.name_contains = Some("webhook_retry".to_string());

    let found = listing(&pool)
        .older_settled(&viewer(), &named, 1)
        .await
        .unwrap();

    assert_eq!(ids(&found), ["wanted"]);
}

/// A page and its counts hold to the Workspaces asked for, and to the Tasks
/// the viewer may read: a follow outlives the access that allowed it.
#[sqlx::test]
async fn a_page_holds_to_its_workspaces_and_to_what_the_viewer_may_read(pool: PgPool) {
    seed_settled(&pool, "here", 10).await;
    seed_in(&pool, "elsewhere", VIEWER, "ws-2").await;
    settle(&pool, "elsewhere", 11).await;
    seed_in(&pool, "foreign", STRANGER, "ws-1").await;
    follow_task(&pool, VIEWER, "foreign").await.unwrap();
    settle(&pool, "foreign", 12).await;
    seed_settled(&pool, "side", 13).await;
    relate(&pool, "side", "here", "forked_from", true).await;
    let listing = listing(&pool);

    let all = listing
        .older_settled(&viewer(), &before(0, None), 50)
        .await
        .unwrap();
    let mut only_one = before(0, None);
    only_one.workspace_ids = Some(vec!["ws-2".to_string()]);
    let one = listing
        .older_settled(&viewer(), &only_one, 50)
        .await
        .unwrap();
    let counts = listing
        .older_settled_counts(&viewer(), &before(0, None))
        .await
        .unwrap();

    assert_eq!(ids(&all), ["here", "elsewhere"]);
    assert_eq!(ids(&one), ["elsewhere"]);
    assert_eq!(counts.iter().map(|row| row.count).sum::<i64>(), 2);
}

/// A family is the followed part of the whole tree, from any Task in it, and
/// ends at a Task the viewer may not read.
#[sqlx::test]
async fn a_family_is_the_followed_readable_tree(pool: PgPool) {
    for id in ["root", "child", "grandchild", "unfollowed", "stranger-root"] {
        let owner = if id == "stranger-root" {
            STRANGER
        } else {
            VIEWER
        };
        seed_in(&pool, id, owner, "ws-1").await;
    }
    seed_in(&pool, "hidden", STRANGER, "ws-1").await;
    seed_in(&pool, "beyond-hidden", VIEWER, "ws-1").await;
    unfollow_task(&pool, VIEWER, "unfollowed").await.unwrap();
    // Followed, yet unreadable: the follow alone must not list it.
    follow_task(&pool, VIEWER, "hidden").await.unwrap();
    relate(&pool, "root", "stranger-root", "created_by", false).await;
    relate(&pool, "child", "root", "created_by", false).await;
    relate(&pool, "grandchild", "child", "created_by", false).await;
    relate(&pool, "unfollowed", "root", "created_by", false).await;
    relate(&pool, "hidden", "root", "created_by", false).await;
    relate(&pool, "beyond-hidden", "hidden", "created_by", false).await;
    let listing = listing(&pool);

    for asked in ["root", "child", "grandchild", "unfollowed"] {
        let family = listing.followed_family(&viewer(), asked).await.unwrap();
        assert_eq!(sorted(&family), ["child", "grandchild", "root"], "{asked}");
    }
    for refused in ["hidden", "stranger-root", "no-such-task"] {
        let family = listing.followed_family(&viewer(), refused).await.unwrap();
        assert!(family.is_empty(), "{refused}: {:?}", ids(&family));
    }
}
