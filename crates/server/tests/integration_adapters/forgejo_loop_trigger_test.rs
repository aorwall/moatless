#![cfg(feature = "db-tests")]
#![expect(clippy::unwrap_used, reason = "tests fail by panicking")]
//! A Forgejo Loop resolves against its host's instance connection, and opens a
//! Task on a new pull request and on a failed CI run.

use crate::common;

use chrono::Utc;
use moatless_adapter_pull_request::router::PullRequestRouter;
use moatless_backend::state::AppState;
use moatless_core::http_auth::AuthUser;
use moatless_loops::loops::sync::parse_loop;
use moatless_ports::source_control::{CiRun, PullRequestEvent, PullRequestEventKind};
use moatless_types::access_control::Scope;
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use moatless_types::loops::{RoutingMode, SubscriptionMatch};
use moatless_types::source_control::{
    PullRequestRef, SourceControlProviderKind, SourceControlRepo,
};
use moatless_workspace_types::repository::RepositoryRemote;
use moatless_workspaces::compose;
use sqlx::{PgPool, Row};

const HOST: &str = "git.example.com";
const CONNECTION: &str = "conn-forgejo-instance";
const USER: &str = "user-1";

async fn seed_instance_connection(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO adapter_connections \
         (id, adapter_kind, connection_kind, external_account_id, created_by, scope, owner_user_id) \
         VALUES ($1, 'forgejo', 'instance', $2, $3, 'global', NULL)",
    )
    .bind(CONNECTION)
    .bind(HOST)
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
}

async fn connection(state: &AppState) -> AdapterConnection {
    state
        .connection_routing
        .by_id_trusted(CONNECTION)
        .await
        .unwrap()
        .unwrap()
}

fn auth() -> AuthUser {
    AuthUser {
        user_id: uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, USER.as_bytes()),
        login: USER.to_string(),
        role: None,
        provider: None,
        task_id: None,
        is_agent_context: false,
    }
}

#[sqlx::test]
async fn a_forgejo_loop_resolves_against_its_hosts_instance_connection(pool: PgPool) {
    let mut repo = common::make_repository_row("repo-fj", USER);
    repo.provider = Some(SourceControlProviderKind::Forgejo);
    repo.remote = Some(RepositoryRemote {
        url: format!("https://{HOST}/acme/api.git"),
        host_repo: Some(SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            HOST,
            "acme",
            "api",
        )),
    });
    compose::seed_repository(&pool, &repo).await.unwrap();
    common::seed_workspace_placing(&pool, "ws-1", &repo.id, USER).await;
    seed_instance_connection(&pool).await;
    let state = common::test_app_state(pool.clone());

    let loops = vec![
        parse_loop(
            "---\non: pull_request\nname: review\n---\n\nReview this PR.\n",
            "review",
        )
        .unwrap(),
        parse_loop(
            "---\non: pull_request\nname: fix-ci\nadapterConfig:\n  create_on: check_run\n  check_run:\n    names: [ci.yml]\n    conclusions: [failure]\n---\n\nFix the build.\n",
            "fix-ci",
        )
        .unwrap(),
    ];
    let summary = state
        .loop_sync
        .sync_loops(&repo, &auth(), loops)
        .await
        .unwrap();
    assert!(summary.skipped.is_empty(), "{:?}", summary.skipped);
    assert_eq!(summary.created, 2);

    let rows = sqlx::query(
        "SELECT aes.adapter_kind, aes.connection_id, aes.source_matcher FROM subscriptions aes \
         JOIN loops t ON t.id = aes.loop_id WHERE t.source_repository_id = $1",
    )
    .bind(&repo.id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.get::<String, _>("adapter_kind"), "forgejo");
        assert_eq!(row.get::<String, _>("connection_id"), CONNECTION);
        assert_eq!(row.get::<String, _>("source_matcher"), "acme/api");
    }
}

/// A local repository's Workspace, so opening a Task needs no credential.
async fn seed_local_workspace(pool: &PgPool) {
    let mut repo = common::make_repository_row("repo-local", USER);
    repo.provider = None;
    repo.remote = None;
    compose::seed_repository(pool, &repo).await.unwrap();
    common::seed_workspace_placing(pool, common::FIXTURE_WORKSPACE, "repo-local", USER).await;
}

async fn seed_loop(state: &AppState, id: &str, repository: &str, config: serde_json::Value) {
    let now = Utc::now();
    moatless_loops::loops::test_support::upsert_subscription(
        &state.loops,
        &SubscriptionMatch {
            name: id.to_string(),
            id: id.to_string(),
            adapter_kind: AdapterKind::Forgejo,
            connection_id: CONNECTION.to_string(),
            source_matcher: repository.to_string(),
            source_name: None,
            routing_mode: RoutingMode::BySubject,
            event_filter: serde_json::json!([]),
            workspace_id: common::FIXTURE_WORKSPACE.to_string(),
            prompt_template: Some("Look at it.".to_string()),
            task_name: None,
            tag_ids: vec![],
            memory_preload: Vec::new(),
            agent_properties: Default::default(),
            skills: Vec::new(),
            run_as_user_id: Some(USER.to_string()),
            agent_profile: moatless_types::agent::AgentProfile::ClaudeCode,
            model: None,
            close_after_settled_days: None,
            settle_after_hours: None,
            node_selector: None,
            stop_when_done: None,
            room: None,
            message_buffer_seconds: None,
            allow_direct_send: false,
            close_task_on_close: false,
            adapter_config: Some(config),
            ongoing_task_id: None,
            notify_on_success: false,
            active: true,
            created_by: USER.to_string(),
            scope: Scope::User,
            owner_user_id: Some(USER.to_string()),
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .unwrap();
}

fn router(state: &AppState) -> PullRequestRouter {
    PullRequestRouter::new(
        state.connection_routing.clone(),
        state.loop_reader.clone(),
        state.task_bindings.clone(),
        state.user_directory.clone(),
        state.routing.clone(),
        state.relation_recorder.clone(),
        state.task_reader.clone(),
        state.loop_task_opener.clone(),
        state.loop_turns.clone(),
        state.task_closer.clone(),
        None,
    )
}

fn event(repo: &str, number: u64, activity: PullRequestEventKind) -> PullRequestEvent {
    PullRequestEvent {
        pull_request: PullRequestRef {
            provider: SourceControlProviderKind::Forgejo,
            host: HOST.to_string(),
            owner: "acme".to_string(),
            repo: repo.to_string(),
            number,
        },
        sender: "ada".to_string(),
        author: Some("ada".to_string()),
        title: "Change it".to_string(),
        html_url: format!("https://{HOST}/acme/{repo}/pulls/{number}"),
        activity,
    }
}

fn opened() -> PullRequestEventKind {
    PullRequestEventKind::Opened {
        body: String::new(),
        head_ref: "change".to_string(),
        base_ref: "main".to_string(),
    }
}

fn failed_run(id: u64, conclusion: &str) -> PullRequestEventKind {
    PullRequestEventKind::CiRun(CiRun {
        id,
        name: "ci.yml".to_string(),
        conclusion: conclusion.to_string(),
        head_sha: format!("{id:040}"),
        html_url: format!("https://{HOST}/acme/web/actions/runs/{id}"),
        post_merge: false,
    })
}

/// The Tasks `loop_id` opened, by their pull request binding.
async fn tasks_of(pool: &PgPool, loop_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT subject_key FROM task_bindings WHERE loop_id = $1 AND origin = 'ingress' \
         ORDER BY subject_key",
    )
    .bind(loop_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn a_forgejo_loop_opens_a_task_on_a_new_pull_request_and_on_a_failed_ci_run(pool: PgPool) {
    seed_local_workspace(&pool).await;
    seed_instance_connection(&pool).await;
    let state = common::test_app_state(pool.clone());
    seed_loop(&state, "loop-review", "acme/api", serde_json::json!({})).await;
    seed_loop(
        &state,
        "loop-fix-ci",
        "acme/web",
        serde_json::json!({
            "create_on": "check_run",
            "check_run": {"names": ["ci.yml"], "conclusions": ["failure"]}
        }),
    )
    .await;
    let connection = connection(&state).await;
    let router = router(&state);
    let deliver = async |event: PullRequestEvent| {
        router
            .deliver(&connection, &event, None, "https://moatless.example.com")
            .await
            .unwrap();
    };

    deliver(event("api", 1, opened())).await;
    assert_eq!(
        tasks_of(&pool, "loop-review").await,
        [format!("forgejo:{HOST}/acme/api#1")]
    );

    // The check-run loop waits for its workflow, not the opening.
    deliver(event("web", 2, opened())).await;
    deliver(event("web", 2, failed_run(9, "cancelled"))).await;
    assert!(tasks_of(&pool, "loop-fix-ci").await.is_empty());
    deliver(event("web", 2, failed_run(10, "failure"))).await;
    assert_eq!(
        tasks_of(&pool, "loop-fix-ci").await,
        [format!("forgejo:{HOST}/acme/web#2")]
    );

    // A failed run on the review loop's pull request opens nothing new, and a
    // repository with no loop opens nothing.
    deliver(event("api", 1, failed_run(11, "failure"))).await;
    deliver(event("other", 3, opened())).await;
    let tasks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tasks, 2);
}
