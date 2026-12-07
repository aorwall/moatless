//! `LoopDao::apply_declared_loops` against a real database.

use std::collections::HashSet;

use chrono::Utc;
use sqlx::PgPool;

use moatless_types::access_control::Scope;
use moatless_types::agent::AgentProfile;
use moatless_types::loops::RoutingMode;

use super::LoopDao;
use crate::loops::models::{ManagedLoopUpsert, NewScheduleSource, ResolvedDeclaredLoop};

const REPO: &str = "repo-1";

fn upsert(source_key: &str, name: &str) -> ManagedLoopUpsert {
    ManagedLoopUpsert {
        source_repository_id: REPO.to_string(),
        workspace_id: "ws-1".to_string(),
        source_key: source_key.to_string(),
        source_config_path: format!(".moatless/loops/{source_key}/LOOP.md"),
        trigger_name: name.to_string(),
        kind: "schedule".to_string(),
        scope: Scope::Global,
        owner_user_id: None,
        created_by: "user-1".to_string(),
        routing_mode: RoutingMode::BySubject,
        prompt: None,
        tag_ids: Vec::new(),
        memory_preload: Vec::new(),
        agent_properties: Default::default(),
        skills: Vec::new(),
        agent_profile: AgentProfile::ClaudeCode,
        model: None,
        close_after_settled_days: None,
        settle_after_hours: None,
        stop_when_done: None,
        message_buffer_seconds: None,
        room: None,
        fallback_to_other_agent: true,
        adapter: None,
        schedule: Some(NewScheduleSource {
            cron_expression: "0 0 6 * * * *".to_string(),
            timezone: "UTC".to_string(),
            message_template: "Run.".to_string(),
            next_fire_at: Utc::now() + chrono::Duration::hours(1),
        }),
    }
}

async fn sync(dao: &LoopDao, loops: &[ManagedLoopUpsert]) {
    let present: HashSet<String> = loops.iter().map(|l| l.source_key.clone()).collect();
    dao.reconcile_managed_loops(REPO, loops, &present)
        .await
        .unwrap();
}

fn declared(source_key: &str, user: &str) -> ResolvedDeclaredLoop {
    ResolvedDeclaredLoop {
        source_repository_id: REPO.to_string(),
        source_key: source_key.to_string(),
        run_as_user_id: user.to_string(),
    }
}

struct Row {
    active: bool,
    deleted: bool,
    config_source: String,
    name: String,
    run_as: Option<String>,
}

async fn row(pool: &PgPool, source_key: &str) -> Row {
    let (active, deleted, config_source, name, run_as): (
        bool,
        bool,
        String,
        String,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT t.active, t.deleted, t.config_source, t.name, r.run_as_user_id
         FROM loops t JOIN loop_configs r ON r.loop_id = t.id
         WHERE t.source_key = $1 OR t.id = $1",
    )
    .bind(source_key)
    .fetch_one(pool)
    .await
    .unwrap();
    Row {
        active,
        deleted,
        config_source,
        name,
        run_as,
    }
}

async fn insert_api_loop(pool: &PgPool, id: &str) {
    sqlx::query(
        "INSERT INTO loops (id, name, kind, active, scope, created_by)
         VALUES ($1, 'api', 'adapter_event', true, 'global', 'user-1')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO loop_configs (loop_id, workspace_id, routing_mode, agent_profile, run_as_user_id)
         VALUES ($1, 'ws-1', 'by_subject', 'claude-code', 'someone')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test]
async fn the_database_is_made_to_match_the_declared_loops(pool: PgPool) {
    let dao = LoopDao::new(pool.clone());
    sync(
        &dao,
        &[
            upsert("listed", "Listed"),
            upsert("unlisted", "Unlisted"),
            upsert("overridden", "Overridden"),
            upsert("tombstoned", "Tombstoned"),
        ],
    )
    .await;
    insert_api_loop(&pool, "ir_api").await;
    // An earlier activation of the Loop the list no longer names.
    sqlx::query("UPDATE loops SET active = true WHERE source_key = 'unlisted'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE loop_configs SET run_as_user_id = 'old' WHERE loop_id IN (SELECT id FROM loops WHERE source_key = 'unlisted')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE loops SET config_source = 'manual' WHERE source_key = 'overridden'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE loops SET config_source = 'manual', deleted = true WHERE source_key = 'tombstoned'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let applied = dao
        .apply_declared_loops(&[declared("listed", "user-a"), declared("missing", "user-a")])
        .await
        .unwrap();

    assert_eq!(
        applied.matched,
        vec![(REPO.to_string(), "listed".to_string())],
        "an entry with no Loop row matches nothing"
    );
    let listed = row(&pool, "listed").await;
    assert!(listed.active);
    assert_eq!(listed.run_as.as_deref(), Some("user-a"));
    let unlisted = row(&pool, "unlisted").await;
    assert!(!unlisted.active);
    assert_eq!(unlisted.run_as, None);

    let api = row(&pool, "ir_api").await;
    assert!(
        api.deleted && !api.active,
        "an API-authored Loop is tombstoned"
    );
    assert_eq!(api.run_as, None);

    for key in ["overridden", "tombstoned"] {
        let reset = row(&pool, key).await;
        assert_eq!(reset.config_source, "git", "{key}");
        assert!(!reset.deleted, "{key}");
        assert!(!reset.active, "{key}");
    }

    // Idempotent: a second application changes nothing.
    let again = dao
        .apply_declared_loops(&[declared("listed", "user-a")])
        .await
        .unwrap();
    assert_eq!(
        (again.deactivated, again.tombstoned, again.reset_to_git),
        (0, 0, 0)
    );
}

#[sqlx::test]
async fn a_reset_loop_takes_its_configuration_from_the_next_sync(pool: PgPool) {
    let dao = LoopDao::new(pool.clone());
    sync(&dao, &[upsert("overridden", "Old name")]).await;
    sqlx::query("UPDATE loops SET config_source = 'manual'")
        .execute(&pool)
        .await
        .unwrap();

    sync(&dao, &[upsert("overridden", "Edited in Git")]).await;
    assert_eq!(row(&pool, "overridden").await.name, "Old name");

    dao.apply_declared_loops(&[declared("overridden", "user-a")])
        .await
        .unwrap();
    sync(&dao, &[upsert("overridden", "Edited in Git")]).await;

    let loop_ = row(&pool, "overridden").await;
    assert_eq!(loop_.name, "Edited in Git");
    assert!(loop_.active);
    assert_eq!(loop_.run_as.as_deref(), Some("user-a"));
}
