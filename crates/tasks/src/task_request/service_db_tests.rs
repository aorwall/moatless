//! PostgreSQL tests for a task request's service: the refusals it makes, and
//! what an approval and a follow-up leave behind.

use std::sync::Arc;

use moatless_types::access_control::{Isolation, SandboxClearance};
use sqlx::PgPool;

use super::*;
use crate::message::send::SelfEchoGuard;
use crate::task::dao::TaskDao as _;
use crate::task::test_support::{make_task_row, seed_task};
use moatless_workspaces::test_support::make_repository_row;

const OWNER: &str = "user-1";

struct NoEcho;

/// No Sandbox runs here, so a wake has nothing to reach.
struct NoWake;

#[async_trait::async_trait]
impl SandboxWaker for NoWake {
    async fn wake(&self, _task_id: &str) -> Result<(), String> {
        Ok(())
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
    requests_for(pool, OWNER).await
}

/// Tasks `req-1`, `req-2` and `prod-1`, owned by `owner`.
async fn requests_for(pool: &PgPool, owner: &str) -> TaskRequests {
    let repo = make_repository_row("repo-1", owner);
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .unwrap();
    for task_id in ["req-1", "req-2", "prod-1"] {
        seed_task(pool, &make_task_row(task_id, owner))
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
    sandbox_of(OWNER)
}

/// `req-1`'s Sandbox, acting for `owner`.
fn sandbox_of(owner: &str) -> ScopeContext {
    ScopeContext::user(owner).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx-1".to_string(),
        isolation: Isolation::Trusted,
        reach: Some(vec!["req-1".to_string()].into()),
        feedback_handle: false,
        handles_all_feedback: false,
        enforced: false,
        trusted_senders: Default::default(),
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

/// A person with `threadGroupsEnabled` on, and their id.
async fn seed_grouping_user(pool: &PgPool) -> String {
    let id = Uuid::new_v4();
    sqlx::query(
        r#"INSERT INTO users (id, login, email, provider, created_at, last_login_at, settings)
           VALUES ($1, $2, $3, 'github', now(), now(), $4)"#,
    )
    .bind(id)
    .bind(format!("user-{id}"))
    .bind(format!("{id}@example.com"))
    .bind(serde_json::json!({ "t3": { "threadGroupsEnabled": true } }))
    .execute(pool)
    .await
    .unwrap();
    id.to_string()
}

/// `prod-1` approved for `req-1`'s request, by `approver`.
async fn approved(requests: &TaskRequests, approver: &str) -> Uuid {
    let asked = requests
        .request(&sandbox_of(approver), "req-1", ask())
        .await
        .unwrap();
    let id = Uuid::parse_str(&asked.request_id).unwrap();
    let person = ScopeContext::user(approver);
    let approving = requests.begin_approval(&person, "req-1", id).await.unwrap();
    requests
        .complete_approval(&person, "albert", &approving, "prod-1")
        .await
        .unwrap();
    id
}

#[sqlx::test]
async fn an_approved_task_joins_its_requesters_thread_group(pool: PgPool) {
    let approver = seed_grouping_user(&pool).await;
    let requests = requests_for(&pool, &approver).await;
    let store = crate::task::dao::store_over(&pool);
    for task_id in ["req-1", "prod-1"] {
        store.follow_task(&approver, task_id).await.unwrap();
    }

    approved(&requests, &approver).await;

    let groups: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT group_id FROM task_follows WHERE user_id = $1 AND task_id IN ('req-1', 'prod-1')",
    )
    .bind(&approver)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(groups.len(), 2);
    assert!(groups[0].is_some() && groups[0] == groups[1], "{groups:?}");
}

#[sqlx::test]
async fn a_follow_up_names_no_task_to_reply_to(pool: PgPool) {
    let requests = requests(&pool).await;
    let id = approved(&requests, OWNER).await;

    requests
        .follow_up(&sandbox(), "req-1", id, "And yesterday?")
        .await
        .unwrap();

    let (text, source): (String, Option<String>) = sqlx::query_as(
        "SELECT text, source_task_id FROM task_inbox WHERE task_id = 'prod-1' \
          ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        source, None,
        "a source task becomes a `moat send` reply line"
    );
    assert!(text.contains("Never message that task yourself"), "{text}");
}
