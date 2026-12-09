//! `LoopDao::apply_declared_loops`, the activation that drives it and the
//! startup run-as check, against a real database.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use sqlx::PgPool;

use moatless_core::config::DeclaredLoop;
use moatless_ports::identity::{MockUserResolver, RunAsUser, UserResolver};
use moatless_types::access_control::Scope;
use moatless_types::agent::AgentProfile;
use moatless_types::loops::RoutingMode;
use moatless_workspace_ports::{MockRepositoryReader, RepositoryReader};
use moatless_workspace_types::repository::{Repository, RepositoryKind};

use super::LoopDao;
use crate::loops::activation::{DeclaredLoopActivation, LoopRunAsCheck};
use crate::loops::models::{
    LoopSourceRow, ManagedLoopUpsert, NewAdapterEventSource, NewScheduleSource,
    ResolvedDeclaredLoop,
};
use moatless_adapter_model::loops::LoopReader;
use moatless_types::access_control::ScopeContext;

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
        policy: None,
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

const BOT: &str = "00000000-0000-0000-0000-00000000b07a";
const PERSON: &str = "00000000-0000-0000-0000-0000000a0a11";

fn users() -> Arc<dyn UserResolver> {
    let mut users = MockUserResolver::new();
    users.expect_run_as_target().returning(|reference| {
        let user = |id: &str, login: &str, is_bot| RunAsUser {
            id: id.parse().unwrap(),
            login: login.to_string(),
            is_bot,
        };
        Ok(match reference {
            "triage[bot]" | BOT => Some(user(BOT, "triage[bot]", true)),
            "aorwall" | PERSON => Some(user(PERSON, "aorwall", false)),
            _ => None,
        })
    });
    Arc::new(users)
}

fn repositories() -> Arc<dyn RepositoryReader> {
    let mut repositories = MockRepositoryReader::new();
    repositories.expect_global_by_remote_url().returning(|_| {
        Ok(Some(Repository {
            id: REPO.to_string(),
            name: "repo".to_string(),
            kind: RepositoryKind::Git,
            remote: None,
            default_branch: None,
            description: None,
            provider: None,
            scope: Scope::Global,
            owner_user_id: None,
            created_by: None,
            deleted: false,
            created_at: None,
            updated_at: None,
        }))
    });
    Arc::new(repositories)
}

fn entry(loop_name: &str, run_as: &str) -> DeclaredLoop {
    DeclaredLoop {
        repo: "https://github.com/acme/ops".to_string(),
        loop_name: loop_name.to_string(),
        run_as: run_as.to_string(),
    }
}

#[sqlx::test]
async fn activation_refuses_a_person_or_a_missing_user_as_run_as(pool: PgPool) {
    let dao = Arc::new(LoopDao::new(pool.clone()));
    sync(
        &dao,
        &[
            upsert("by-bot", "By bot"),
            upsert("by-person", "By person"),
            upsert("by-nobody", "By nobody"),
        ],
    )
    .await;

    DeclaredLoopActivation::new(
        dao.clone(),
        users(),
        repositories(),
        vec![
            entry("by-bot", "triage[bot]"),
            entry("by-person", "aorwall"),
            entry("by-nobody", "ghost"),
        ],
    )
    .apply()
    .await;

    let by_bot = row(&pool, "by-bot").await;
    assert!(by_bot.active);
    assert_eq!(by_bot.run_as.as_deref(), Some(BOT));
    for key in ["by-person", "by-nobody"] {
        let refused = row(&pool, key).await;
        assert!(!refused.active, "{key}");
        assert_eq!(refused.run_as, None, "{key}");
    }
}

#[sqlx::test]
async fn startup_refuses_a_loop_run_as_a_person(pool: PgPool) {
    let dao = Arc::new(LoopDao::new(pool.clone()));
    sync(
        &dao,
        &[upsert("by-bot", "By bot"), upsert("by-person", "By person")],
    )
    .await;
    // Stored before this rule, or kept while Helm `loops` is unset.
    dao.apply_declared_loops(&[declared("by-bot", BOT), declared("by-person", PERSON)])
        .await
        .unwrap();

    let refused = LoopRunAsCheck::new(dao.clone(), users())
        .check()
        .await
        .unwrap_err();
    assert!(refused.contains("By person"), "{refused}");
    assert!(refused.contains("aorwall"), "{refused}");
    assert!(!refused.contains("By bot"), "{refused}");

    dao.apply_declared_loops(&[declared("by-bot", "ghost")])
        .await
        .unwrap();
    let refused = LoopRunAsCheck::new(dao.clone(), users())
        .check()
        .await
        .unwrap_err();
    assert!(refused.contains("missing user ghost"), "{refused}");

    dao.apply_declared_loops(&[declared("by-bot", BOT)])
        .await
        .unwrap();
    LoopRunAsCheck::new(dao, users())
        .check()
        .await
        .expect("only bots run Loops");
}

#[sqlx::test]
async fn a_resync_stores_the_policy_the_loop_now_names_even_one_undefined(pool: PgPool) {
    let dao = LoopDao::new(pool.clone());
    let named = |policy: &str| ManagedLoopUpsert {
        policy: Some(policy.to_string()),
        ..upsert("reviewer", "Reviewer")
    };
    sync(&dao, &[named("member")]).await;
    sync(&dao, &[named("undefined")]).await;
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT c.policy FROM loop_configs c JOIN loops l ON l.id = c.loop_id
          WHERE l.source_key = 'reviewer'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored.as_deref(), Some("undefined"));
}

fn slack_upsert(source_key: &str, channel: &str, extras: &[&str]) -> ManagedLoopUpsert {
    ManagedLoopUpsert {
        kind: "adapter_event".to_string(),
        adapter: Some(NewAdapterEventSource {
            adapter_kind: "slack".to_string(),
            connection_id: "conn-slack".to_string(),
            source_matcher: channel.to_string(),
            extra_source_matchers: extras.iter().map(ToString::to_string).collect(),
            source_name: None,
            event_filter: serde_json::json!([]),
            adapter_config: None,
            allow_direct_send: false,
            close_task_on_close: true,
            notify_on_success: false,
        }),
        schedule: None,
        ..upsert(source_key, source_key)
    }
}

async fn loop_id(pool: &PgPool, source_key: &str) -> String {
    sqlx::query_scalar("SELECT id FROM loops WHERE source_key = $1")
        .bind(source_key)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn found(dao: &LoopDao, channel: &str) -> Option<String> {
    dao.subscription_for_source("slack", channel)
        .await
        .unwrap()
        .map(|subscription| subscription.id)
}

#[sqlx::test]
async fn a_slack_loop_is_found_by_each_channel_it_lists(pool: PgPool) {
    let dao = LoopDao::new(pool.clone());
    sync(
        &dao,
        &[
            slack_upsert("alerts", "C-CRITICAL", &["C-MAJOR"]),
            slack_upsert("triage", "C-TRIAGE", &[]),
        ],
    )
    .await;
    dao.apply_declared_loops(&[declared("alerts", "user-a"), declared("triage", "user-a")])
        .await
        .unwrap();
    let (alerts, triage) = (
        loop_id(&pool, "alerts").await,
        loop_id(&pool, "triage").await,
    );

    assert_eq!(found(&dao, "C-CRITICAL").await, Some(alerts.clone()));
    assert_eq!(
        found(&dao, "C-MAJOR").await,
        Some(alerts.clone()),
        "an extra channel"
    );
    assert_eq!(found(&dao, "C-TRIAGE").await, Some(triage));
    assert_eq!(found(&dao, "C-OTHER").await, None);
    let listed = dao
        .subscriptions_for_source("slack", "C-MAJOR")
        .await
        .unwrap();
    assert_eq!(
        listed.into_iter().map(|s| s.id).collect::<Vec<_>>(),
        vec![alerts.clone()]
    );

    let record = dao
        .get(&alerts, &ScopeContext::admin("user-1"))
        .await
        .unwrap()
        .unwrap();
    let LoopSourceRow::AdapterEvent(source) = record.source else {
        panic!("an adapter-event Loop");
    };
    assert_eq!(source.source_matcher, "C-CRITICAL");
    assert_eq!(source.extra_source_matchers, vec!["C-MAJOR".to_string()]);
}
