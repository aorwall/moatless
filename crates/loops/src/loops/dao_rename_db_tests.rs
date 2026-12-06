//! `LoopDao::rename_connection` against a real database.

use chrono::Utc;
use sqlx::PgPool;

use moatless_types::access_control::Scope;
use moatless_types::adapter::AdapterKind;
use moatless_types::agent::AgentProfile;
use moatless_types::loops::{RoutingMode, SubscriptionMatch};

use super::LoopDao;

fn subscription(connection_id: &str) -> SubscriptionMatch {
    SubscriptionMatch {
        name: "review".to_string(),
        id: "lp_rename".into(),
        adapter_kind: AdapterKind::Github,
        connection_id: connection_id.into(),
        source_matcher: "acme/api".into(),
        source_name: None,
        routing_mode: RoutingMode::BySubject,
        event_filter: serde_json::json!([]),
        workspace_id: "ws-1".into(),
        prompt_template: None,
        task_name: None,
        tag_ids: vec![],
        memory_preload: Vec::new(),
        agent_properties: Default::default(),
        skills: Vec::new(),
        run_as_user_id: Some("alice".into()),
        agent_profile: AgentProfile::ClaudeCode,
        model: None,
        close_after_settled_days: None,
        settle_after_hours: None,
        node_selector: None,
        stop_when_done: None,
        room: None,
        message_buffer_seconds: None,
        allow_direct_send: false,
        adapter_config: None,
        ongoing_task_id: None,
        close_task_on_close: false,
        notify_on_success: false,
        active: true,
        created_by: "alice".into(),
        scope: Scope::Global,
        owner_user_id: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

async fn connection_ids(pool: &PgPool) -> (Vec<String>, Vec<String>) {
    let subscriptions = sqlx::query_scalar("SELECT connection_id FROM subscriptions")
        .fetch_all(pool)
        .await
        .unwrap();
    let bindings = sqlx::query_scalar("SELECT connection_id FROM task_bindings ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    (subscriptions, bindings)
}

#[sqlx::test]
async fn a_rename_moves_subscriptions_and_bindings_and_runs_once(pool: PgPool) {
    let dao = LoopDao::new(pool.clone());
    dao.upsert_subscription(&subscription("pc_old"))
        .await
        .unwrap();
    for (id, connection) in [("tb-1", "pc_old"), ("tb-2", "pc_other")] {
        sqlx::query(
            "INSERT INTO task_bindings \
                 (id, task_id, adapter_kind, subject_kind, subject_key, connection_id) \
             VALUES ($1, 'task-1', 'github', 'pull_request', $1, $2)",
        )
        .bind(id)
        .bind(connection)
        .execute(&pool)
        .await
        .unwrap();
    }

    assert_eq!(dao.rename_connection("pc_old", "github").await.unwrap(), 2);
    assert_eq!(dao.rename_connection("pc_old", "github").await.unwrap(), 0);

    assert_eq!(
        connection_ids(&pool).await,
        (
            vec!["github".to_string()],
            vec!["github".to_string(), "pc_other".to_string()]
        )
    );
}
