//! PostgreSQL tests for the feedback store.

use chrono::Utc;
use moatless_types::access_control::{Clearance, Isolation, SandboxClearance, ScopeContext};
use moatless_workspaces::test_support::make_repository_row;
use sqlx::PgPool;

use crate::activities::mapping::ConversationWrite;
use crate::feedback::dao::{FeedbackDao, PgFeedbackDao};
use crate::feedback::models::{Feedback, FeedbackFilter};
use crate::message::test_support as message_fixtures;
use crate::record_access::StoredLabel;
use crate::task::test_support::make_task_row;

const USER: &str = "user-1";

/// Keep whichever workspace `make_task_row` already names, since `insert_task`
/// refuses a row without one.
const KEEP_FIXTURE_WORKSPACE: Option<&str> = None;

/// Seed the repo + task that the listing query joins to.
async fn seed_task(pool: &PgPool, task_id: &str, repo_id: &str, workspace_id: Option<&str>) {
    let repo = make_repository_row(repo_id, USER);
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .expect("seed repo");

    let mut task = make_task_row(task_id, USER);
    task.repository_id = Some(repo_id.to_string());
    if let Some(workspace_id) = workspace_id {
        task.workspace_id = Some(workspace_id.to_string());
    }
    crate::task::test_support::seed_task(pool, &task)
        .await
        .expect("seed task");
}

/// Record a completed tool call on the seeded Message `message_uuid`, at
/// block `ordinal`.
async fn seed_activity(
    pool: &PgPool,
    task_id: &str,
    ordinal: i32,
    message_uuid: &str,
    tool_use_id: Option<&str>,
) {
    let row = crate::activities::mapping::ActivityRow {
        activity_id: format!("{message_uuid}:{ordinal}"),
        task_id: task_id.to_string(),
        ordinal,
        message_uuid: Some(message_uuid.to_string()),
        parent_uuid: None,
        kind: crate::activities::mapping::ActivityKind::ToolCall,
        status: crate::activities::mapping::ActivityStatus::Completed,
        tool_use_id: tool_use_id.map(str::to_string),
        summary: "Bash".to_string(),
        payload: serde_json::json!({}),
        is_error: false,
    };
    let conversation = ConversationWrite {
        activities: vec![row],
        ..ConversationWrite::default()
    };
    message_fixtures::seed_activities(pool, task_id, message_uuid, &conversation)
        .await
        .expect("seed activity");
}

/// Seed a minimal Message, so `latest_activity`'s message-only
/// fallback has a row to find.
async fn seed_message(pool: &PgPool, task_id: &str, uuid: &str) {
    let msg = crate::message::test_support::make_message_row(task_id, uuid);
    message_fixtures::seed_message(pool, &msg, &[], &ConversationWrite::default())
        .await
        .expect("seed message");
}

/// A user-scoped [`ScopeContext`], matching the rows the fixtures seed (owner =
/// `user_id`, no team memberships).
fn user_scope(user_id: &str) -> ScopeContext {
    ScopeContext::user(user_id.to_string())
}

fn filter() -> FeedbackFilter {
    FeedbackFilter {
        scope: user_scope(USER),
        workspace_id: None,
        repository_id: None,
        task_id: None,
        source: None,
        surface: None,
        category: None,
        status: None,
        created_by: None,
        since: None,
        limit: 50,
        offset: 0,
    }
}

fn sample(feedback_id: &str, task_id: &str, surface: &str) -> Feedback {
    Feedback {
        feedback_id: feedback_id.to_string(),
        task_id: task_id.to_string(),
        message_uuid: None,
        tool_use_id: None,
        source: "user".to_string(),
        surface: surface.to_string(),
        category: None,
        comment: "looks good".to_string(),
        metadata: None,
        created_by: "user-1".to_string(),
        created_at: Utc::now(),
        status: "open".to_string(),
        status_note: None,
        status_updated_by: None,
        status_updated_at: None,
        label: StoredLabel::unresolved(),
    }
}

#[sqlx::test]
async fn insert_and_find_round_trips(pool: PgPool) {
    let dao = PgFeedbackDao(pool);
    let mut row = sample("fb-1", "task-1", "task");
    row.category = Some("environment".to_string());
    dao.insert(&row).await.expect("insert");

    let fetched = dao.find_by_id("fb-1").await.expect("find").expect("row");
    assert_eq!(fetched.feedback_id, "fb-1");
    assert_eq!(fetched.category.as_deref(), Some("environment"));
    assert_eq!(fetched.task_id, "task-1");
    assert_eq!(fetched.surface, "task");
    assert_eq!(fetched.comment, "looks good");
    assert_eq!(fetched.source, "user");
    assert!(fetched.message_uuid.is_none());
    assert!(fetched.tool_use_id.is_none());
}

#[sqlx::test]
async fn list_for_task_filters_and_orders(pool: PgPool) {
    let dao = PgFeedbackDao(pool);

    let mut a1 = sample("fb-a1", "task-x", "task");
    a1.created_at = Utc::now() - chrono::Duration::seconds(60);
    dao.insert(&a1).await.unwrap();

    let mut a2 = sample("fb-a2", "task-x", "message");
    a2.message_uuid = Some("msg-1".to_string());
    dao.insert(&a2).await.unwrap();

    let b1 = sample("fb-b1", "task-y", "task");
    dao.insert(&b1).await.unwrap();

    let listed = dao.list_for_task("task-x").await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].feedback_id, "fb-a1");
    assert_eq!(listed[1].feedback_id, "fb-a2");

    let other = dao.list_for_task("task-y").await.unwrap();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].feedback_id, "fb-b1");
}

#[sqlx::test]
async fn a_new_row_is_open_with_no_status_metadata(pool: PgPool) {
    let dao = PgFeedbackDao(pool);
    dao.insert(&sample("fb-1", "task-1", "task")).await.unwrap();

    let fetched = dao.find_by_id("fb-1").await.unwrap().unwrap();
    assert_eq!(fetched.status, "open");
    assert!(fetched.status_note.is_none());
    assert!(fetched.status_updated_by.is_none());
    assert!(fetched.status_updated_at.is_none());
}

#[sqlx::test]
async fn update_status_sets_note_and_stamps_the_reader(pool: PgPool) {
    let dao = PgFeedbackDao(pool);
    dao.insert(&sample("fb-1", "task-1", "task")).await.unwrap();

    let updated = dao
        .update_status(
            "fb-1",
            "fixed",
            Some("landed in #700".to_string()),
            "reader-1",
        )
        .await
        .unwrap()
        .expect("row exists");
    assert_eq!(updated.status, "fixed");
    assert_eq!(updated.status_note.as_deref(), Some("landed in #700"));
    assert_eq!(updated.status_updated_by.as_deref(), Some("reader-1"));
    assert!(updated.status_updated_at.is_some());

    // A later status with no note clears the previous reason rather than
    // inheriting it.
    let cleared = dao
        .update_status("fb-1", "not_relevant", None, "reader-2")
        .await
        .unwrap()
        .expect("row exists");
    assert_eq!(cleared.status, "not_relevant");
    assert!(cleared.status_note.is_none());
    assert_eq!(cleared.status_updated_by.as_deref(), Some("reader-2"));
}

#[sqlx::test]
async fn update_status_is_none_for_an_unknown_id(pool: PgPool) {
    let dao = PgFeedbackDao(pool);
    let missing = dao
        .update_status("nope", "fixed", None, "reader-1")
        .await
        .unwrap();
    assert!(missing.is_none());
}

#[sqlx::test]
async fn list_filters_by_status(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool);
    dao.insert(&sample("fb-open", "task-x", "task"))
        .await
        .unwrap();
    dao.insert(&sample("fb-fixed", "task-x", "task"))
        .await
        .unwrap();
    dao.update_status("fb-fixed", "fixed", None, "reader-1")
        .await
        .unwrap();

    let fixed = FeedbackFilter {
        status: Some("fixed".to_string()),
        ..filter()
    };
    let (items, total) = dao.list(&fixed).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(items[0].feedback.feedback_id, "fb-fixed");

    let open = FeedbackFilter {
        status: Some("open".to_string()),
        ..filter()
    };
    let (items, total) = dao.list(&open).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(items[0].feedback.feedback_id, "fb-open");
}

#[sqlx::test]
async fn metadata_round_trips(pool: PgPool) {
    let dao = PgFeedbackDao(pool);
    let mut row = sample("fb-meta", "task-meta", "preview_failure");
    row.metadata = Some(serde_json::json!({"preview_error": "boom"}));
    dao.insert(&row).await.unwrap();

    let fetched = dao.find_by_id("fb-meta").await.unwrap().unwrap();
    assert_eq!(
        fetched.metadata.unwrap()["preview_error"],
        serde_json::json!("boom")
    );
}

#[sqlx::test]
async fn list_returns_newest_first_with_task_context(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", Some("ws-a")).await;
    let dao = PgFeedbackDao(pool);

    let mut older = sample("fb-old", "task-x", "task");
    older.created_at = Utc::now() - chrono::Duration::seconds(60);
    dao.insert(&older).await.unwrap();
    dao.insert(&sample("fb-new", "task-x", "task"))
        .await
        .unwrap();

    let (items, total) = dao.list(&filter()).await.unwrap();

    assert_eq!(total, 2);
    assert_eq!(items[0].feedback.feedback_id, "fb-new");
    assert_eq!(items[1].feedback.feedback_id, "fb-old");
    assert_eq!(items[0].repository_id.as_deref(), Some("repo-a"));
    // `repositories` is owned by `crates/workspaces`; the DAO leaves the name
    // for the handler to resolve via `RepositoryReader`.
    assert_eq!(items[0].repository_name, None);
    assert_eq!(items[0].workspace_id.as_deref(), Some("ws-a"));
    assert_eq!(items[0].task_title, "Test task task-x");
}

#[sqlx::test]
async fn list_filters_by_workspace_repository_and_task(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", Some("ws-a")).await;
    seed_task(&pool, "task-y", "repo-b", Some("ws-b")).await;
    let dao = PgFeedbackDao(pool);
    dao.insert(&sample("fb-a", "task-x", "task")).await.unwrap();
    dao.insert(&sample("fb-b", "task-y", "task")).await.unwrap();

    let by_workspace = FeedbackFilter {
        workspace_id: Some("ws-a".to_string()),
        ..filter()
    };
    let (items, total) = dao.list(&by_workspace).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(items[0].feedback.feedback_id, "fb-a");

    let by_repo = FeedbackFilter {
        repository_id: Some("repo-b".to_string()),
        ..filter()
    };
    let (items, _) = dao.list(&by_repo).await.unwrap();
    assert_eq!(items[0].feedback.feedback_id, "fb-b");

    let by_task = FeedbackFilter {
        task_id: Some("task-x".to_string()),
        ..filter()
    };
    let (items, _) = dao.list(&by_task).await.unwrap();
    assert_eq!(items[0].feedback.feedback_id, "fb-a");
}

#[sqlx::test]
async fn list_filters_by_source_surface_category_submitter_and_age(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool);

    let mut agent = sample("fb-agent", "task-x", "message");
    agent.source = "agent".to_string();
    agent.message_uuid = Some("msg-1".to_string());
    agent.created_by = "user-2".to_string();
    agent.created_at = Utc::now() - chrono::Duration::days(30);
    agent.category = Some("environment".to_string());
    dao.insert(&agent).await.unwrap();
    dao.insert(&sample("fb-user", "task-x", "task"))
        .await
        .unwrap();

    let by_source = FeedbackFilter {
        source: Some("agent".to_string()),
        ..filter()
    };
    let (items, _) = dao.list(&by_source).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].feedback.feedback_id, "fb-agent");

    let by_surface = FeedbackFilter {
        surface: Some("task".to_string()),
        ..filter()
    };
    let (items, _) = dao.list(&by_surface).await.unwrap();
    assert_eq!(items[0].feedback.feedback_id, "fb-user");

    let by_category = FeedbackFilter {
        category: Some("environment".to_string()),
        ..filter()
    };
    let (items, total) = dao.list(&by_category).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(items[0].feedback.feedback_id, "fb-agent");

    let by_submitter = FeedbackFilter {
        created_by: Some("user-2".to_string()),
        ..filter()
    };
    let (items, _) = dao.list(&by_submitter).await.unwrap();
    assert_eq!(items[0].feedback.feedback_id, "fb-agent");

    let recent = FeedbackFilter {
        since: Some(Utc::now() - chrono::Duration::days(1)),
        ..filter()
    };
    let (items, total) = dao.list(&recent).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(items[0].feedback.feedback_id, "fb-user");
}

/// A user with no access to the task must not read its feedback, and the total
/// must not count it either — a total that outruns the page leaks existence.
#[sqlx::test]
async fn list_hides_feedback_on_tasks_the_caller_cannot_read(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool);
    dao.insert(&sample("fb-a", "task-x", "task")).await.unwrap();

    let stranger = FeedbackFilter {
        scope: user_scope("user-other"),
        ..filter()
    };
    let (items, total) = dao.list(&stranger).await.unwrap();
    assert!(items.is_empty());
    assert_eq!(total, 0);
}

/// `feedback.handle` lets a non-admin's Sandbox read feedback on tasks its owner
/// cannot read, as a triage Loop run as a bot does; without it the audience
/// still hides them.
#[sqlx::test]
async fn feedback_handle_lists_feedback_on_tasks_the_owner_cannot_read(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool);
    dao.insert(&Feedback {
        label: StoredLabel::of(&Isolation::Trusted, None),
        ..sample("fb-a", "task-x", "task")
    })
    .await
    .unwrap();

    let bot = |handles_all_feedback| FeedbackFilter {
        scope: user_scope("bot").with_clearance(Clearance::Sandbox(SandboxClearance {
            sandbox_id: "sbx-bot".to_string(),
            isolation: Isolation::Trusted,
            reach: Some(std::sync::Arc::from(vec!["task-bot".to_string()])),
            feedback_handle: true,
            handles_all_feedback,
            enforced: true,
            trusted_senders: Default::default(),
        })),
        ..filter()
    };
    let (items, total) = dao.list(&bot(true)).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(items[0].feedback.feedback_id, "fb-a");
    let (items, total) = dao.list(&bot(false)).await.unwrap();
    assert!(items.is_empty());
    assert_eq!(total, 0);
}

/// Open access holds `feedback.handle` at its widest without any policy
/// granting it, so a Sandbox under it still lists only its audience.
#[sqlx::test]
async fn open_access_lists_only_the_owners_feedback(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool);
    dao.insert(&Feedback {
        label: StoredLabel::of(&Isolation::Trusted, None),
        ..sample("fb-a", "task-x", "task")
    })
    .await
    .unwrap();

    let open = moatless_access::TaskAccess::open();
    let clearance = moatless_core::clearance::of_sandbox(
        "sbx-bot",
        Some(&open),
        Some(vec!["task-bot".to_string()]),
    );
    let Clearance::Sandbox(sandbox) = &clearance else {
        unreachable!("of_sandbox returns a Sandbox clearance")
    };
    assert!(sandbox.feedback_handle);
    assert!(!clearance.handles_all_feedback());

    let (items, total) = dao
        .list(&FeedbackFilter {
            scope: user_scope("bot").with_clearance(clearance),
            ..filter()
        })
        .await
        .unwrap();
    assert!(items.is_empty());
    assert_eq!(total, 0);
}

/// The total counts the whole filtered set, so an offset past the end still
/// reports it rather than coming back as zero.
#[sqlx::test]
async fn list_pages_without_losing_the_total(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool);
    for i in 0..3 {
        let mut row = sample(&format!("fb-{i}"), "task-x", "task");
        row.created_at = Utc::now() - chrono::Duration::seconds(i);
        dao.insert(&row).await.unwrap();
    }

    let page = FeedbackFilter {
        limit: 2,
        ..filter()
    };
    let (items, total) = dao.list(&page).await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(total, 3);

    let past_end = FeedbackFilter {
        limit: 2,
        offset: 10,
        ..filter()
    };
    let (items, total) = dao.list(&past_end).await.unwrap();
    assert!(items.is_empty());
    assert_eq!(total, 3);
}

#[sqlx::test]
async fn latest_activity_prefers_the_latest_tool_call(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    seed_message(&pool, "task-x", "msg-1").await;
    seed_activity(&pool, "task-x", 1, "msg-1", Some("tool-1")).await;
    seed_activity(&pool, "task-x", 2, "msg-1", Some("tool-2")).await;
    let dao = PgFeedbackDao(pool);

    let found = dao.latest_activity("task-x").await.unwrap().unwrap();
    assert_eq!(
        found.message_uuid,
        message_fixtures::seeded_uuid("msg-1").to_string()
    );
    assert_eq!(found.tool_use_id.as_deref(), Some("tool-2"));
}

#[sqlx::test]
async fn latest_activity_falls_back_to_the_latest_message_with_no_tool_call(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    seed_message(&pool, "task-x", "msg-1").await;
    seed_message(&pool, "task-x", "msg-2").await;
    let dao = PgFeedbackDao(pool);

    let found = dao.latest_activity("task-x").await.unwrap().unwrap();
    assert_eq!(
        found.message_uuid,
        message_fixtures::seeded_uuid("msg-2").to_string()
    );
    assert!(found.tool_use_id.is_none());
}

#[sqlx::test]
async fn latest_activity_is_none_for_a_task_with_no_messages(pool: PgPool) {
    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool);

    assert!(dao.latest_activity("task-x").await.unwrap().is_none());
}

/// The owner's enforced Sandbox, isolated as `isolation` and reaching `task-a`.
fn sandbox(isolation: Isolation) -> ScopeContext {
    user_scope(USER).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx-a".to_string(),
        isolation,
        reach: Some(std::sync::Arc::from(vec!["task-a".to_string()])),
        feedback_handle: true,
        handles_all_feedback: false,
        enforced: true,
        trusted_senders: Default::default(),
    }))
}

fn prod() -> Isolation {
    Isolation::Sealed {
        profile: "prod".to_string(),
    }
}

#[sqlx::test]
async fn a_sandbox_lists_trusted_feedback_and_sealed_feedback_on_its_profile(pool: PgPool) {
    seed_task(&pool, "task-a", "repo-1", KEEP_FIXTURE_WORKSPACE).await;
    seed_task(&pool, "task-b", "repo-2", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool.clone());
    let label = |task: &str, isolation: &Isolation| {
        StoredLabel::written_by(&sandbox(isolation.clone()).clearance, task)
    };
    for (id, task, label) in [
        ("fb-a-sealed", "task-a", label("task-a", &prod())),
        ("fb-b-sealed", "task-b", label("task-b", &prod())),
        (
            "fb-b-trusted",
            "task-b",
            label("task-b", &Isolation::Trusted),
        ),
        ("fb-b-unresolved", "task-b", StoredLabel::unresolved()),
        ("fb-b-person", "task-b", StoredLabel::of(&prod(), None)),
    ] {
        dao.insert(&Feedback {
            label,
            ..sample(id, task, "task")
        })
        .await
        .unwrap();
    }

    let read = |scope| {
        let dao = PgFeedbackDao(pool.clone());
        async move {
            let (items, total) = dao
                .list(&FeedbackFilter { scope, ..filter() })
                .await
                .unwrap();
            let mut ids: Vec<String> = items.into_iter().map(|i| i.feedback.feedback_id).collect();
            ids.sort();
            (ids, total)
        }
    };
    assert_eq!(
        read(sandbox(prod())).await,
        (
            vec![
                "fb-a-sealed".to_string(),
                "fb-b-person".to_string(),
                "fb-b-sealed".to_string(),
                "fb-b-trusted".to_string()
            ],
            4
        )
    );
    assert_eq!(
        read(sandbox(Isolation::Trusted)).await,
        (vec!["fb-b-trusted".to_string()], 1)
    );
    assert_eq!(read(user_scope(USER)).await.1, 5);
}

/// Task creation refuses a trusted child of a sealed parent; should one exist,
/// the label read still keeps it from the parent's sealed rows even within the
/// parent's tree, while a sealed child on the parent's profile reads them.
#[sqlx::test]
async fn a_trusted_child_reads_no_row_its_sealed_parent_wrote(pool: PgPool) {
    seed_task(&pool, "task-parent", "repo-1", KEEP_FIXTURE_WORKSPACE).await;
    seed_task(&pool, "task-child", "repo-2", KEEP_FIXTURE_WORKSPACE).await;
    let dao = PgFeedbackDao(pool.clone());
    let parent = user_scope(USER).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx-parent".to_string(),
        isolation: prod(),
        reach: Some(std::sync::Arc::from(vec!["task-parent".to_string()])),
        feedback_handle: true,
        handles_all_feedback: false,
        enforced: true,
        trusted_senders: Default::default(),
    }));
    dao.insert(&Feedback {
        label: StoredLabel::written_by(&parent.clearance, "task-parent"),
        ..sample("fb-parent", "task-parent", "task")
    })
    .await
    .unwrap();

    let child = |isolation: Isolation| {
        user_scope(USER).with_clearance(Clearance::Sandbox(SandboxClearance {
            sandbox_id: "sbx-child".to_string(),
            isolation,
            reach: Some(std::sync::Arc::from(vec![
                "task-child".to_string(),
                "task-parent".to_string(),
            ])),
            feedback_handle: true,
            handles_all_feedback: false,
            enforced: true,
            trusted_senders: Default::default(),
        }))
    };
    let listed = |scope| {
        let dao = PgFeedbackDao(pool.clone());
        async move {
            let (items, _) = dao
                .list(&FeedbackFilter { scope, ..filter() })
                .await
                .unwrap();
            items
                .into_iter()
                .map(|i| i.feedback.feedback_id)
                .collect::<Vec<_>>()
        }
    };
    assert!(listed(child(Isolation::Trusted)).await.is_empty());
    assert_eq!(listed(child(prod())).await, ["fb-parent"]);
}

/// `feedback.handle` also lets the triage bot close feedback on a task its
/// owner cannot read; without a policy granting it, the task read refuses.
#[sqlx::test]
async fn feedback_handle_sets_status_on_tasks_the_owner_cannot_read(pool: PgPool) {
    use crate::feedback::operations::FeedbackNotes;
    use crate::feedback::schemas::UpdateFeedbackStatusRequest;
    use crate::task::dao::PgTaskDao;
    use crate::task::operations::TaskCommands;
    use moatless_types::feedback::FeedbackStatus;
    use std::sync::Arc;

    seed_task(&pool, "task-x", "repo-a", KEEP_FIXTURE_WORKSPACE).await;
    let dao = Arc::new(PgFeedbackDao(pool.clone()));
    dao.insert(&Feedback {
        label: StoredLabel::of(&Isolation::Trusted, None),
        ..sample("fb-a", "task-x", "task")
    })
    .await
    .unwrap();
    let tasks = TaskCommands::new(Arc::new(PgTaskDao::new(pool)));
    let notes = FeedbackNotes::new(dao);
    let bot = |handles_all_feedback| {
        user_scope("bot").with_clearance(Clearance::Sandbox(SandboxClearance {
            sandbox_id: "sbx-bot".to_string(),
            isolation: Isolation::Trusted,
            reach: Some(std::sync::Arc::from(vec!["task-bot".to_string()])),
            feedback_handle: true,
            handles_all_feedback,
            enforced: true,
            trusted_senders: Default::default(),
        }))
    };
    let fixed = || UpdateFeedbackStatusRequest {
        status: FeedbackStatus::Fixed,
        note: Some("Fixed by #1".to_string()),
    };

    let refused = crate::feedback::service::set_feedback_status(
        &tasks,
        &notes,
        &bot(false),
        "fb-a".into(),
        fixed(),
    )
    .await;
    assert!(refused.is_err());
    let row = crate::feedback::service::set_feedback_status(
        &tasks,
        &notes,
        &bot(true),
        "fb-a".into(),
        fixed(),
    )
    .await
    .expect("a granted bot sets status");
    assert_eq!(row.status, "fixed");
    assert_eq!(row.status_updated_by.as_deref(), Some("bot"));
}
