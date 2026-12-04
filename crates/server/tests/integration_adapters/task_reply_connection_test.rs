#![cfg(feature = "db-tests")]
#![expect(clippy::expect_used, reason = "tests fail by panicking")]
//! `POST /api/v1/tasks/{task_id}/reply` resolves the reply's connection against
//! the caller whether or not the request names a binding, unless the caller is
//! one the Task posts as. No Adapter is installed, so nothing is ever sent.

use crate::common;

use chrono::Utc;
use sqlx::PgPool;
use tower::ServiceExt;

use moatless_backend::adapters::routes::adapter_router;
use moatless_backend::state::AppState;
use moatless_tasks::task::models::Task;
use moatless_tasks::task::test_support as task_fixtures;
use moatless_types::access_control::Scope;
use moatless_types::adapter::{AdapterConnection, AdapterKind};
use moatless_types::task::Visibility;

use common::{
    USER_1, USER_2, authed_json_request, body_json, make_task_row, test_app_state, user_scope,
};

const TASK: &str = "task-reply-connection";
const CONNECTION: &str = "pc_owner_slack";

/// `task`, bound once through a connection only `USER_1` can see.
async fn harness(pool: &PgPool, task: Task) -> AppState {
    let state = test_app_state(pool.clone());
    task_fixtures::seed_task(pool, &task)
        .await
        .expect("seed task");
    let now = Utc::now();
    let connection = state
        .adapter_connections
        .save(
            &user_scope(USER_1),
            &AdapterConnection {
                id: CONNECTION.into(),
                adapter_kind: AdapterKind::Slack,
                connection_kind: "workspace".into(),
                scope_value: "T1".into(),
                credential_ref: None,
                webhook_secret: None,
                transport_config: serde_json::json!({}),
                created_by: USER_1.into(),
                scope: Scope::User,
                owner_user_id: Some(USER_1.into()),
                created_at: now,
                updated_at: now,
            },
        )
        .await
        .expect("seed connection");
    state
        .task_bindings
        .bind(
            &connection,
            None,
            TASK,
            "slack",
            "thread",
            "T1:C1:1700000000.000100",
            serde_json::json!({}),
            "test",
            None,
            &Default::default(),
        )
        .await
        .expect("seed binding");
    state
}

async fn reply(state: &AppState, user: &str) -> (u16, String) {
    let (router, _) = adapter_router(state.clone());
    let response = router
        .oneshot(authed_json_request(
            "POST",
            &format!("/api/v1/tasks/{TASK}/reply"),
            user,
            serde_json::json!({ "text": "hello" }),
        ))
        .await
        .expect("route answers");
    let status = response.status().as_u16();
    (status, body_json(response).await.to_string())
}

#[sqlx::test]
async fn a_reply_naming_no_binding_cannot_borrow_the_owners_connection(pool: PgPool) {
    let mut task = make_task_row(TASK, USER_1);
    task.visibility = Visibility::Public;
    let state = harness(&pool, task).await;

    let (status, body) = reply(&state, USER_2).await;
    assert_eq!(status, 404);
    assert!(body.contains(CONNECTION), "{body}");
}

/// A Loop's Task binds through the Loop's connection, which another user may
/// own, and its sandbox calls as the Task's run-as user.
#[sqlx::test]
async fn a_tasks_run_as_user_replies_through_the_loops_connection(pool: PgPool) {
    let mut task = make_task_row(TASK, USER_2);
    task.run_as_user_id = Some(USER_2.into());
    let state = harness(&pool, task).await;

    let (_, body) = reply(&state, USER_2).await;
    assert!(!body.contains(CONNECTION), "{body}");
    assert!(body.contains("No adapters configured"), "{body}");
}
