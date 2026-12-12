//! PostgreSQL tests for the refusals a task request's service makes before it
//! sends anything.

use std::sync::Arc;

use moatless_types::access_control::{Isolation, SandboxClearance};
use sqlx::PgPool;

use super::*;
use crate::message::send::SelfEchoGuard;
use crate::task::test_support::{make_task_row, seed_task};
use moatless_workspaces::test_support::make_repository_row;

const OWNER: &str = "user-1";

struct NoEcho;

/// Every test here is refused before anything is sent, so nothing wakes.
struct NoWake;

#[async_trait::async_trait]
impl SandboxWaker for NoWake {
    async fn wake(&self, task_id: &str) -> Result<(), String> {
        panic!("woke {task_id}")
    }
}

impl SelfEchoGuard for NoEcho {
    fn sent_recently(&self, _task_id: &str, _ext_id: &str) -> bool {
        false
    }
    fn candidate_ids(&self, _adapter: Option<&str>, ext_id: &str) -> Vec<String> {
        vec![ext_id.to_string()]
    }
}

async fn requests(pool: &PgPool) -> TaskRequests {
    let repo = make_repository_row("repo-1", OWNER);
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .unwrap();
    for task_id in ["req-1", "req-2", "prod-1"] {
        seed_task(pool, &make_task_row(task_id, OWNER))
            .await
            .unwrap();
    }
    let tasks = Arc::new(crate::task::dao::store_over(pool));
    let messages = MessageSendService::new(
        Arc::new(crate::message::dao::PgMessageDao(pool.clone())),
        tasks.clone(),
        Arc::new(crate::task_turn::dao::PgTaskTurnDao(pool.clone())),
        moatless_core::file_storage::test_support::files_from(vec![]),
        Arc::new(NoEcho),
        crate::inbox::InboxService::new(pool.clone()),
        None,
    );
    TaskRequests::new(
        pool.clone(),
        Arc::new(TaskCommands::new(tasks)),
        Arc::new(messages),
        Arc::new(NoWake),
    )
}

fn ask() -> NewTaskRequest {
    NewTaskRequest {
        workspace: "prod-logs".to_string(),
        message: "Why did checkout fail?".to_string(),
        reason: String::new(),
    }
}

/// The owner's own Sandbox on `req-1`.
fn sandbox() -> ScopeContext {
    ScopeContext::user(OWNER).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx-1".to_string(),
        isolation: Isolation::Trusted,
        reach: Some(vec!["req-1".to_string()].into()),
        feedback_read: false,
        reads_all_feedback: false,
        enforced: false,
    }))
}

#[sqlx::test]
async fn a_sandbox_cannot_answer_even_its_own_tasks_request(pool: PgPool) {
    let requests = requests(&pool).await;
    let asked = requests.request(&sandbox(), "req-1", ask()).await.unwrap();
    let id = Uuid::parse_str(&asked.request_id).unwrap();

    let approve = requests.begin_approval(&sandbox(), "req-1", id).await;
    assert!(matches!(approve, Err(TaskRequestError::Forbidden(_))));
    let decline = requests.decline(&sandbox(), "bot", "req-1", id).await;
    assert!(matches!(decline, Err(TaskRequestError::Forbidden(_))));

    let person = ScopeContext::user(OWNER);
    assert!(requests.begin_approval(&person, "req-1", id).await.is_ok());
}

#[sqlx::test]
async fn an_approval_runs_the_new_task_on_the_requesters_profile_and_model(pool: PgPool) {
    let requests = requests(&pool).await;
    sqlx::query(
        "UPDATE tasks SET agent_profile = 'codex', model = 'gpt-6.1-sol' WHERE task_id = 'req-1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let asked = requests.request(&sandbox(), "req-1", ask()).await.unwrap();
    let id = Uuid::parse_str(&asked.request_id).unwrap();

    let approving = requests
        .begin_approval(&ScopeContext::user(OWNER), "req-1", id)
        .await
        .unwrap();

    assert_eq!(approving.agent_profile, AgentProfile::Codex);
    assert_eq!(approving.model.as_deref(), Some("gpt-6.1-sol"));
}

#[sqlx::test]
async fn a_sealed_task_cannot_request(pool: PgPool) {
    let requests = requests(&pool).await;
    sqlx::query(
        "UPDATE tasks SET access = jsonb_build_object('version', 1, 'levers', '{}'::jsonb, \
         'profile', 'staging', 'sealed', '{}'::jsonb) WHERE task_id = 'req-1'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let refused = requests.request(&sandbox(), "req-1", ask()).await;
    assert!(matches!(refused, Err(TaskRequestError::Forbidden(_))));
    assert!(requests.request(&sandbox(), "req-2", ask()).await.is_ok());
}

#[sqlx::test]
async fn a_follow_up_names_only_its_own_tasks_request(pool: PgPool) {
    let requests = requests(&pool).await;
    let asked = requests.request(&sandbox(), "req-1", ask()).await.unwrap();
    let id = Uuid::parse_str(&asked.request_id).unwrap();

    let elsewhere = requests
        .follow_up(&ScopeContext::user(OWNER), "req-2", id, "And now?")
        .await;
    assert!(matches!(elsewhere, Err(TaskRequestError::NotFound(_))));
    let unapproved = requests
        .follow_up(&ScopeContext::user(OWNER), "req-1", id, "And now?")
        .await;
    assert!(matches!(unapproved, Err(TaskRequestError::LinkClosed(_))));
}
