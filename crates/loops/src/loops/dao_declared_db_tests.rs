//! Loop activation from the declared `loops`, held in memory, against a real
//! database: what fires, as whom, and that nothing about it is stored.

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
use crate::loops::activation::DeclaredLoopActivation;
use crate::loops::models::{
    LoopSourceRow, ManagedLoopSource, ManagedLoopUpsert, NewAdapterEventSource, NewScheduleSource,
};
use moatless_adapter_model::loops::LoopReader;
use moatless_types::access_control::ScopeContext;
use moatless_types::adapter::AdapterKind;

const REPO: &str = "repo-1";

fn upsert(source_key: &str, name: &str) -> ManagedLoopUpsert {
    ManagedLoopUpsert {
        source_repository_id: REPO.to_string(),
        workspace_id: "ws-1".to_string(),
        source_key: source_key.to_string(),
        source_config_path: format!(".moatless/loops/{source_key}/LOOP.md"),
        trigger_name: name.to_string(),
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
        output_schema: None,
        room: None,
        fallback_to_other_agent: true,
        source: ManagedLoopSource::Schedule(NewScheduleSource {
            cron_expression: "0 0 6 * * * *".to_string(),
            timezone: "UTC".to_string(),
            message_template: "Run.".to_string(),
            next_fire_at: Utc::now() - chrono::Duration::minutes(1),
        }),
    }
}

async fn sync(dao: &LoopDao, loops: &[ManagedLoopUpsert]) {
    let present: HashSet<String> = loops.iter().map(|l| l.source_key.clone()).collect();
    dao.reconcile_managed_loops(REPO, loops, &present)
        .await
        .unwrap();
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

/// Every stored column of the Loop tables, so a test can show activation
/// writes none of them.
async fn stored(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT row_to_json(t)::text || row_to_json(r)::text
         FROM loops t JOIN loop_configs r ON r.loop_id = t.id ORDER BY t.id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn id_of(pool: &PgPool, source_key: &str) -> String {
    sqlx::query_scalar("SELECT id FROM loops WHERE source_key = $1")
        .bind(source_key)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A re-sync must store a changed schema too, and dropping the key clears it.
#[sqlx::test]
async fn a_loops_output_schema_follows_its_declaration(pool: PgPool) {
    let dao = LoopDao::new(pool.clone());
    let mut declared = upsert("typed", "Typed");
    for schema in [
        Some(serde_json::json!({ "required": ["verdict"] })),
        Some(serde_json::json!({ "required": ["summary"] })),
        None,
    ] {
        declared.output_schema = schema.clone();
        sync(&dao, std::slice::from_ref(&declared)).await;
        let id = id_of(&pool, "typed").await;
        let stored = dao.find_loop_spawn_config(&id).await.unwrap();
        assert_eq!(stored.output_schema, schema);
    }
}

#[sqlx::test]
async fn a_declared_loop_fires_as_its_bot_and_nothing_is_stored(pool: PgPool) {
    let dao = Arc::new(LoopDao::new(pool.clone()));
    sync(
        &dao,
        &[
            upsert("by-bot", "By bot"),
            upsert("by-person", "By person"),
            upsert("by-nobody", "By nobody"),
            upsert("unlisted", "Unlisted"),
        ],
    )
    .await;
    let before = stored(&pool).await;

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

    assert_eq!(stored(&pool).await, before, "activation writes no Loop row");
    let claimed = dao.claim_due_schedules("worker", 10).await.unwrap();
    let by_bot = id_of(&pool, "by-bot").await;
    assert_eq!(
        claimed
            .iter()
            .map(|s| (s.loop_id.as_str(), s.run_as_user_id.as_deref()))
            .collect::<Vec<_>>(),
        vec![(by_bot.as_str(), Some(BOT))],
        "only the Loop declared with a bot fires, as that bot"
    );
    for key in ["by-person", "by-nobody", "unlisted"] {
        let config = dao
            .find_loop_spawn_config(&id_of(&pool, key).await)
            .await
            .unwrap();
        assert_eq!(config.run_as_user_id, None, "{key}");
    }
}

#[sqlx::test]
async fn a_new_list_replaces_the_previous_one(pool: PgPool) {
    let dao = Arc::new(LoopDao::new(pool.clone()));
    sync(
        &dao,
        &[upsert("first", "First"), upsert("second", "Second")],
    )
    .await;
    let activation = |name: &str| {
        DeclaredLoopActivation::new(
            dao.clone(),
            users(),
            repositories(),
            vec![entry(name, "triage[bot]")],
        )
    };

    activation("first").apply().await;
    activation("second").apply().await;

    let first = dao
        .find_loop_spawn_config(&id_of(&pool, "first").await)
        .await
        .unwrap();
    assert_eq!(first.run_as_user_id, None, "no longer listed");
    let second = dao
        .find_loop_spawn_config(&id_of(&pool, "second").await)
        .await
        .unwrap();
    assert_eq!(second.run_as_user_id.as_deref(), Some(BOT));
}

#[sqlx::test]
async fn a_refresh_picks_up_a_bot_created_after_startup(pool: PgPool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dao = Arc::new(LoopDao::new(pool.clone()));
    sync(&dao, &[upsert("late", "Late")]).await;
    let created = Arc::new(AtomicBool::new(false));
    let mut users = MockUserResolver::new();
    let seen = created.clone();
    users.expect_run_as_target().returning(move |_| {
        Ok(seen.load(Ordering::SeqCst).then(|| RunAsUser {
            id: BOT.parse().unwrap(),
            login: "triage[bot]".to_string(),
            is_bot: true,
        }))
    });
    let activation = DeclaredLoopActivation::new(
        dao.clone(),
        Arc::new(users),
        repositories(),
        vec![entry("late", "triage[bot]")],
    );
    let run_as = || async {
        dao.find_loop_spawn_config(&id_of(&pool, "late").await)
            .await
            .unwrap()
            .run_as_user_id
    };

    activation.apply().await;
    assert_eq!(run_as().await, None, "the bot does not exist yet");
    created.store(true, Ordering::SeqCst);
    activation.refresh().await;

    assert_eq!(run_as().await.as_deref(), Some(BOT));
}

fn slack_upsert(source_key: &str, channel: &str, extras: &[&str]) -> ManagedLoopUpsert {
    ManagedLoopUpsert {
        source: ManagedLoopSource::AdapterEvent(NewAdapterEventSource {
            adapter_kind: AdapterKind::Slack,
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
        ..upsert(source_key, source_key)
    }
}

async fn found(dao: &LoopDao, channel: &str) -> Option<String> {
    dao.subscription_for_source("slack", channel)
        .await
        .unwrap()
        .map(|subscription| subscription.id)
}

#[sqlx::test]
async fn a_slack_loop_is_found_by_each_channel_it_lists(pool: PgPool) {
    let dao = Arc::new(LoopDao::new(pool.clone()));
    sync(
        &dao,
        &[
            slack_upsert("alerts", "C-CRITICAL", &["C-MAJOR"]),
            slack_upsert("triage", "C-TRIAGE", &[]),
        ],
    )
    .await;
    DeclaredLoopActivation::new(
        dao.clone(),
        users(),
        repositories(),
        vec![
            entry("alerts", "triage[bot]"),
            entry("triage", "triage[bot]"),
        ],
    )
    .apply()
    .await;
    let (alerts, triage) = (id_of(&pool, "alerts").await, id_of(&pool, "triage").await);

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
