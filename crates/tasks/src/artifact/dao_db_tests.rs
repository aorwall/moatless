//! PostgreSQL tests for the artifact store.

use sqlx::PgPool;

use super::{ArtifactDao, NewFork, PgArtifactDao};
use crate::artifact::models::DataAccess;
use crate::message::dao::{MessageDao, PgMessageDao};
use crate::record_access::StoredLabel;
use crate::task::test_support::seed_bare_task;
use moatless_types::activity::ArtifactShown;
use moatless_types::task::Visibility;

async fn reserve(dao: &PgArtifactDao, id: &str, slug: &str, title: &str) -> (String, i32) {
    let r = dao
        .reserve_version(
            id,
            "task-1",
            slug,
            title,
            "user-1",
            &StoredLabel::unresolved(),
        )
        .await
        .expect("reserve")
        .expect("reserved");
    (r.artifact_id, r.reserved_version)
}

async fn cached_reader(pool: &PgPool) -> PgArtifactDao {
    let reader = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .max_lifetime(None)
        .idle_timeout(None)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    PgArtifactDao(reader)
}

async fn publish(dao: &PgArtifactDao) {
    reserve(dao, "art-a", "report", "Report").await;
    dao.commit_version(
        "art-a",
        1,
        "Report",
        &DataAccess::default(),
        Some(Visibility::Public),
        None,
    )
    .await
    .unwrap()
    .unwrap();
}

#[sqlx::test]
async fn cached_artifact_lookup_survives_unrelated_column_changes(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = cached_reader(&pool).await;
    publish(&dao).await;
    for change in [
        "ALTER TABLE task_artifacts ADD COLUMN rollout_metadata text",
        "ALTER TABLE task_artifacts DROP COLUMN rollout_metadata",
    ] {
        let before = dao.find_by_id("art-a").await.unwrap().unwrap();
        sqlx::query(change).execute(&pool).await.unwrap();
        for _ in 0..2 {
            let after = dao.find_by_id("art-a").await.unwrap().unwrap();
            assert_eq!(after.artifact_id, before.artifact_id);
            assert_eq!(after.title, before.title);
            assert_eq!(after.published_versions, before.published_versions);
        }
    }
    dao.0.close().await;
}

#[sqlx::test]
async fn cached_artifact_listing_survives_unrelated_column_changes(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = cached_reader(&pool).await;
    publish(&dao).await;
    for change in [
        "ALTER TABLE task_artifacts ADD COLUMN rollout_metadata text",
        "ALTER TABLE task_artifacts DROP COLUMN rollout_metadata",
    ] {
        assert_eq!(dao.list_for_task("task-1").await.unwrap().len(), 1);
        sqlx::query(change).execute(&pool).await.unwrap();
        for _ in 0..2 {
            let rows = dao.list_for_task("task-1").await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].artifact_id, "art-a");
            assert_eq!(rows[0].visibility, Visibility::Public);
        }
    }
    dao.0.close().await;
}

#[sqlx::test]
async fn cached_artifact_writes_survive_unrelated_column_changes(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = cached_reader(&pool).await;
    publish(&dao).await;
    for (index, change) in [
        "ALTER TABLE task_artifacts ADD COLUMN rollout_metadata text",
        "ALTER TABLE task_artifacts DROP COLUMN rollout_metadata",
    ]
    .into_iter()
    .enumerate()
    {
        dao.set_visibility("art-a", Visibility::Private)
            .await
            .unwrap()
            .unwrap();
        let mut fork = NewFork {
            artifact_id: format!("fork-before-{index}"),
            task_id: "task-1".into(),
            slug: format!("fork-before-{index}"),
            title: "Fork".into(),
            created_by: "user-1".into(),
            data: DataAccess::default(),
            source_artifact_id: "art-a".into(),
            source_version: 1,
            label: StoredLabel::unresolved(),
        };
        dao.insert_fork(&fork).await.unwrap();
        sqlx::query(change).execute(&pool).await.unwrap();
        publish(&dao).await;
        let row = dao
            .set_visibility("art-a", Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.visibility, Visibility::Public);
        fork.artifact_id = format!("fork-after-{index}");
        fork.slug = fork.artifact_id.clone();
        let row = dao.insert_fork(&fork).await.unwrap();
        assert_eq!(row.forked_from_artifact_id.as_deref(), Some("art-a"));
    }
    dao.0.close().await;
}

#[sqlx::test]
async fn republishing_a_slug_reserves_the_next_version_of_the_same_artifact(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);

    assert_eq!(
        reserve(&dao, "art-a", "report", "Report").await,
        ("art-a".to_string(), 1)
    );
    assert_eq!(
        reserve(&dao, "art-b", "report", "Report").await,
        ("art-a".to_string(), 2)
    );
    assert_eq!(
        reserve(&dao, "art-c", "other", "Other").await,
        ("art-c".to_string(), 1)
    );
}

#[sqlx::test]
async fn an_unpublished_reservation_is_not_listed(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Report").await;

    assert!(dao.list_for_task("task-1").await.unwrap().is_empty());

    dao.commit_version(
        "art-a",
        1,
        "Report",
        &DataAccess::default(),
        Some(Visibility::Public),
        None,
    )
    .await
    .unwrap()
    .expect("row");
    let listed = dao.list_for_task("task-1").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].latest_version, 1);
}

#[sqlx::test]
async fn a_late_commit_of_an_older_version_does_not_roll_back_the_latest(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Old").await;
    reserve(&dao, "art-a", "report", "New").await;

    dao.commit_version(
        "art-a",
        2,
        "New",
        &DataAccess::default(),
        Some(Visibility::Public),
        None,
    )
    .await
    .unwrap();
    let row = dao
        .commit_version(
            "art-a",
            1,
            "Old",
            &DataAccess::default(),
            Some(Visibility::Public),
            None,
        )
        .await
        .unwrap()
        .expect("row");

    assert_eq!(row.latest_version, 2);
    assert_eq!(row.published_versions, [2, 1]);
    assert_eq!(row.title, "New");
}

#[sqlx::test]
async fn committing_an_unknown_artifact_answers_none(pool: PgPool) {
    let dao = PgArtifactDao(pool);
    assert!(
        dao.commit_version(
            "missing",
            1,
            "T",
            &DataAccess::default(),
            Some(Visibility::Public),
            None
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[sqlx::test]
async fn deleting_the_task_deletes_its_artifacts(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool.clone());
    reserve(&dao, "art-a", "report", "Report").await;

    sqlx::query("DELETE FROM tasks WHERE task_id = 'task-1'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(dao.find_by_id("art-a").await.unwrap().is_none());
}

fn shown(version: i32) -> ArtifactShown {
    ArtifactShown {
        artifact_id: "art-a".to_string(),
        version,
        title: "Report".to_string(),
        height: 600,
    }
}

async fn shown_activities(pool: &PgPool) -> Vec<(uuid::Uuid, String, serde_json::Value)> {
    sqlx::query_as(
        "SELECT activity_id, summary, payload FROM conversation_activities \
          WHERE task_id = 'task-1' AND kind = 'artifact_shown' ORDER BY position",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// An inline version is recorded as an `artifact_shown` task event and shown
/// in the thread from it, and a rebuild of the thread shows it again.
#[sqlx::test]
async fn an_inline_commit_shows_the_version_in_the_thread(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool.clone());
    reserve(&dao, "art-a", "report", "Report").await;
    reserve(&dao, "art-a", "report", "Report").await;

    dao.commit_version(
        "art-a",
        1,
        "Report",
        &DataAccess::default(),
        Some(Visibility::Public),
        None,
    )
    .await
    .unwrap();
    let row = dao
        .commit_version(
            "art-a",
            2,
            "Report",
            &DataAccess::default(),
            Some(Visibility::Public),
            Some(shown(2)),
        )
        .await
        .unwrap()
        .expect("row");

    assert_eq!(row.inline_versions, [2]);
    let events: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT payload FROM task_events WHERE task_id = 'task-1' AND sub_type = 'artifact_shown'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(events, [serde_json::to_value(shown(2)).unwrap()]);
    let activities = shown_activities(&pool).await;
    assert_eq!(activities.len(), 1);
    assert_eq!(activities[0].1, "Report");
    assert_eq!(activities[0].2["height"], 600);

    PgMessageDao(pool.clone())
        .rebuild_conversation("task-1")
        .await
        .unwrap();
    assert_eq!(shown_activities(&pool).await, activities);
}

#[sqlx::test]
async fn the_latest_publish_decides_whether_the_page_accepts_data(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Report").await;
    reserve(&dao, "art-a", "report", "Report").await;
    let data = DataAccess {
        accepts_data: true,
        notify_on_data: true,
        rules: None,
        collections: Vec::new(),
    };
    let row = dao
        .commit_version("art-a", 2, "Report", &data, Some(Visibility::Public), None)
        .await
        .unwrap()
        .expect("row");
    assert!(row.accepts_data && row.notify_on_data);

    let row = dao
        .commit_version(
            "art-a",
            1,
            "Report",
            &DataAccess::default(),
            Some(Visibility::Public),
            None,
        )
        .await
        .unwrap()
        .expect("row");
    assert!(row.accepts_data, "an older version left the flags alone");
}

#[sqlx::test]
async fn the_latest_publish_decides_the_visibility(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Report").await;
    reserve(&dao, "art-a", "report", "Report").await;
    let row = dao
        .commit_version(
            "art-a",
            2,
            "Report",
            &DataAccess::default(),
            Some(Visibility::Private),
            None,
        )
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.visibility, Visibility::Private);

    let row = dao
        .commit_version(
            "art-a",
            1,
            "Report",
            &DataAccess::default(),
            Some(Visibility::Public),
            None,
        )
        .await
        .unwrap()
        .expect("row");
    assert_eq!(
        row.visibility,
        Visibility::Private,
        "an older version left it alone"
    );
}

#[sqlx::test]
async fn a_publish_naming_no_visibility_keeps_the_artifacts(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Report").await;
    let row = dao
        .commit_version("art-a", 1, "Report", &DataAccess::default(), None, None)
        .await
        .unwrap()
        .expect("row");
    assert_eq!(
        row.visibility,
        Visibility::Public,
        "a new Artifact starts public"
    );

    dao.set_visibility("art-a", Visibility::Private)
        .await
        .unwrap()
        .expect("row");
    reserve(&dao, "art-a", "report", "Report").await;
    let row = dao
        .commit_version("art-a", 2, "Report", &DataAccess::default(), None, None)
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.visibility, Visibility::Private);
}

#[sqlx::test]
async fn setting_visibility_leaves_updated_at_and_skips_an_unpublished_artifact(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Report").await;
    assert!(
        dao.set_visibility("art-a", Visibility::Private)
            .await
            .unwrap()
            .is_none(),
        "no version is published yet"
    );

    let published = dao
        .commit_version("art-a", 1, "Report", &DataAccess::default(), None, None)
        .await
        .unwrap()
        .expect("row");
    let row = dao
        .set_visibility("art-a", Visibility::Private)
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.visibility, Visibility::Private);
    assert_eq!(row.updated_at, published.updated_at);
}

#[sqlx::test]
async fn the_latest_publish_decides_the_record_rules(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Report").await;
    reserve(&dao, "art-a", "report", "Report").await;
    let rules = crate::artifact::rules::RecordRules::parse(
        r#"{"rulesVersion": 1, "prefixes": {"votes/": {"create": "anyone", "notify": ["create"]}}}"#,
    )
    .unwrap();
    let data = DataAccess {
        accepts_data: true,
        notify_on_data: false,
        rules: Some(rules.clone()),
        collections: Vec::new(),
    };
    let row = dao
        .commit_version("art-a", 2, "Report", &data, Some(Visibility::Public), None)
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.record_rules.as_ref(), Some(&rules));
    let read = dao.find_by_id("art-a").await.unwrap().expect("row");
    assert_eq!(read.record_rules, Some(rules));

    let row = dao
        .commit_version(
            "art-a",
            1,
            "Report",
            &DataAccess::default(),
            Some(Visibility::Public),
            None,
        )
        .await
        .unwrap()
        .expect("row");
    assert!(
        row.record_rules.is_some(),
        "an older version left them alone"
    );
}

#[sqlx::test]
async fn a_commit_records_when_its_version_was_published(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgArtifactDao(pool);
    reserve(&dao, "art-a", "report", "Report").await;
    reserve(&dao, "art-a", "report", "Report").await;
    for version in [2, 1] {
        dao.commit_version(
            "art-a",
            version,
            "Report",
            &DataAccess::default(),
            None,
            None,
        )
        .await
        .unwrap()
        .expect("row");
    }

    let versions = dao.list_versions("art-a").await.unwrap();
    let numbers: Vec<i32> = versions.iter().map(|v| v.version).collect();
    assert_eq!(numbers, [1, 2]);
    assert!(versions.iter().all(|v| v.turn_number.is_none()));
}

#[sqlx::test]
async fn a_fork_is_a_private_first_version_with_its_own_collection(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    seed_bare_task(&pool, "task-2", "open").await;
    let dao = PgArtifactDao(pool.clone());
    reserve(&dao, "art-a", "report", "Report").await;
    let fork = NewFork {
        artifact_id: "art-b".to_string(),
        task_id: "task-2".to_string(),
        slug: "report".to_string(),
        title: "Report".to_string(),
        created_by: "user-2".to_string(),
        data: DataAccess {
            accepts_data: true,
            ..DataAccess::default()
        },
        source_artifact_id: "art-a".to_string(),
        source_version: 1,
        label: StoredLabel::unresolved(),
    };

    let row = dao.insert_fork(&fork).await.unwrap();
    assert_eq!(row.task_id, "task-2");
    assert_eq!(row.latest_version, 1);
    assert_eq!(row.published_versions, [1]);
    assert_eq!(row.visibility, Visibility::Private);
    assert!(row.accepts_data);
    assert_eq!(row.forked_from_artifact_id.as_deref(), Some("art-a"));
    assert_eq!(row.forked_from_version, Some(1));
    assert_eq!(dao.list_versions("art-b").await.unwrap().len(), 1);
    let collection: Option<String> =
        sqlx::query_scalar("SELECT collection_id FROM record_collections WHERE artifact_id = $1")
            .bind("art-b")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(collection.as_deref(), Some("art-b"));

    let again = NewFork {
        artifact_id: "art-c".to_string(),
        ..fork
    };
    assert!(
        dao.insert_fork(&again).await.is_err(),
        "a slug the Task holds is refused"
    );
}

#[sqlx::test]
async fn an_artifact_and_its_page_records_carry_the_publishers_label(pool: PgPool) {
    crate::task::test_support::seed_bare_task(&pool, "task-1", "open").await;
    let label = StoredLabel {
        writer_task_id: Some("task-1".to_string()),
        sealed_profile: Some("prod".to_string()),
    };
    let dao = PgArtifactDao(pool.clone());
    dao.reserve_version("art-a", "task-1", "s", "t", "user-1", &label)
        .await
        .unwrap()
        .expect("reserved");
    // A person's Trusted republish keeps the narrower Sealed label.
    let persons = StoredLabel {
        writer_task_id: None,
        sealed_profile: None,
    };
    dao.reserve_version("art-x", "task-1", "s", "t", "user-1", &persons)
        .await
        .unwrap()
        .expect("reserved");
    let stored = || async {
        sqlx::query_as::<_, StoredLabel>(
            "SELECT writer_task_id, sealed_profile FROM task_artifacts",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let row = stored().await;
    assert_eq!(row, label);
    // A republish Sealed on another profile is refused and changes nothing.
    let elsewhere = StoredLabel {
        writer_task_id: Some("task-1".to_string()),
        sealed_profile: Some("staging".to_string()),
    };
    let refused = dao
        .reserve_version("art-y", "task-1", "s", "t", "user-1", &elsewhere)
        .await
        .unwrap();
    assert!(refused.is_none());
    assert_eq!(stored().await, label);

    use crate::collection::dao::RecordDao as _;
    let record = crate::collection::dao::PgRecordDao(pool.clone())
        .insert_record(
            "art-a",
            "req/1",
            &serde_json::json!({}),
            "reader",
            moatless_api_schemas::artifact::RecordWriter::Page,
            &row,
        )
        .await
        .unwrap()
        .expect("inserted");
    assert_eq!(record.label, label);
}
