//! PostgreSQL tests for an Action request's life: who may request and answer
//! it, what the executor is told, and how a request closes.

use std::sync::Arc;

use moatless_core::config::DeclaredActions;
use moatless_types::access_control::{Isolation, SandboxClearance};
use moatless_types::store::StoreError;
use sqlx::PgPool;

use super::*;
use crate::action::ports::MockActionExecutor;
use crate::action::spec::LoopRef;
use crate::message::send::SelfEchoGuard;
use crate::task::test_support::{make_task_row, seed_task};
use moatless_workspaces::test_support::make_repository_row;

const OWNER: &str = "user-1";

struct NoEcho;

impl SelfEchoGuard for NoEcho {
    fn sent_recently(&self, _task_id: &str, _ext_id: &str) -> bool {
        false
    }
    fn candidate_ids(&self, _adapter: Option<&str>, ext_id: &str) -> Vec<String> {
        vec![ext_id.to_string()]
    }
}

struct NoWake;

#[async_trait::async_trait]
impl SandboxWaker for NoWake {
    async fn wake(&self, _task_id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// `loop-1` is `monitor` in `acme/ops`; no other Loop is anything.
struct Monitor;

#[async_trait::async_trait]
impl LoopProvenance for Monitor {
    async fn is(&self, loop_id: &str, named: &LoopRef) -> Result<bool, StoreError> {
        Ok(loop_id == "loop-1"
            && named.repo == "https://github.com/acme/ops"
            && named.loop_name == "monitor")
    }
}

fn catalog(dry_run: bool) -> ActionCatalog {
    ActionCatalog::from_declared(&DeclaredActions {
        groups: [("responders".to_string(), vec!["alice".to_string()])].into(),
        definitions: vec![json!({
            "name": "restart",
            "title": "Restart a deployment",
            "executor": {
                "kind": "aws-lambda",
                "function": "arn:aws:lambda:eu-north-1:1:function:restart",
                "dryRun": dry_run
            },
            "inputs": { "target": { "enum": ["api", "web"] } },
            "requestedBy": { "loops": [{ "repo": "https://github.com/acme/ops", "loop": "monitor" }] },
            "approvedBy": { "group": "responders" },
            "expiresAfter": "30m"
        })],
        aws_lambda: moatless_core::config::ActionLambdaConfig {
            role_arn: Some("arn:aws:iam::1:role/invoker".to_string()),
        },
    })
    .unwrap()
}

/// `req-1` was opened by a Loop; `manual-1` was not.
async fn actions(pool: &PgPool, executor: MockActionExecutor, dry_run: bool) -> Arc<Actions> {
    let repo = make_repository_row("repo-1", OWNER);
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO loops (id, name, kind, scope, created_by) \
         VALUES ('loop-1', 'Monitor', 'manual', 'global', 'loop-user')",
    )
    .execute(pool)
    .await
    .unwrap();
    for task_id in ["req-1", "manual-1"] {
        seed_task(pool, &make_task_row(task_id, OWNER))
            .await
            .unwrap();
    }
    sqlx::query("UPDATE tasks SET loop_id = 'loop-1' WHERE task_id = 'req-1'")
        .execute(pool)
        .await
        .unwrap();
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
    Arc::new(Actions::new(
        pool.clone(),
        Arc::new(TaskCommands::new(tasks)),
        Arc::new(messages),
        Arc::new(NoWake),
        ActionPorts {
            loops: Arc::new(Monitor),
            executor: Arc::new(executor),
            catalog: Arc::new(catalog(dry_run)),
        },
    ))
}

fn restart(target: &str) -> NewActionRequest {
    NewActionRequest {
        action: "restart".to_string(),
        inputs: json!({ "target": target }).as_object().cloned().unwrap(),
        reason: "5xx on checkout".to_string(),
    }
}

fn sandbox() -> ScopeContext {
    ScopeContext::user(OWNER).with_clearance(Clearance::Sandbox(SandboxClearance {
        sandbox_id: "sbx-1".to_string(),
        isolation: Isolation::Trusted,
        reach: Some(vec!["req-1".to_string(), "manual-1".to_string()].into()),
        feedback_read: false,
        reads_all_feedback: false,
        enforced: false,
        trusted_senders: Default::default(),
    }))
}

fn person() -> ScopeContext {
    ScopeContext::user(OWNER)
}

/// Answer as `login`, naming the hash the request's card shows.
async fn answer_as(
    actions: &Arc<Actions>,
    pool: &PgPool,
    viewer: &ScopeContext,
    login: &str,
    request_id: Uuid,
    approve: bool,
) -> Result<(), ActionError> {
    let shown_hash: String =
        sqlx::query_scalar("SELECT approval_hash FROM action_requests WHERE request_id = $1")
            .bind(request_id)
            .fetch_one(pool)
            .await
            .unwrap();
    let answer = ActionAnswer {
        request_id,
        shown_hash: &shown_hash,
        approve,
        surface: "task",
    };
    actions.answer(viewer, login, "req-1", answer).await
}

async fn status_of(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM action_requests WHERE request_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn only_a_listed_loops_task_may_request_and_only_typed_inputs(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;

    let manual = actions
        .request(&sandbox(), "manual-1", restart("api"))
        .await;
    assert!(matches!(manual, Err(ActionError::Forbidden(_))));
    let bad = actions.request(&sandbox(), "req-1", restart("db")).await;
    assert!(matches!(bad, Err(ActionError::BadRequest(_))));

    let first = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let again = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    assert!(!first.reused);
    assert!(again.reused);
    assert_eq!(again.request_id, first.request_id);
}

#[sqlx::test]
async fn neither_a_sandbox_nor_someone_outside_the_group_may_answer(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();

    let from_sandbox =
        answer_as(&actions, &pool, &sandbox(), "alice", asked.request_id, true).await;
    assert!(matches!(from_sandbox, Err(ActionError::Forbidden(_))));
    let outsider = answer_as(
        &actions,
        &pool,
        &person(),
        "mallory",
        asked.request_id,
        true,
    )
    .await;
    assert!(matches!(outsider, Err(ActionError::Forbidden(_))));
    assert_eq!(status_of(&pool, asked.request_id).await, "pending");
}

#[sqlx::test]
async fn an_approved_run_is_told_the_hash_and_the_first_answer_wins(pool: PgPool) {
    let mut executor = MockActionExecutor::new();
    executor
        .expect_invoke()
        .withf(|_, payload| payload["dry_run"] == json!(true))
        .times(1)
        .returning(|_, _| {
            Ok(Invocation {
                invocation_id: None,
                result: json!({ "would": "restart api" }),
                function_error: None,
            })
        });
    executor
        .expect_invoke()
        .withf(|_, payload| {
            payload["dry_run"] == json!(false)
                && payload["approved_by"] == json!("Alice")
                && payload["preview"] == json!({ "would": "restart api" })
                && payload["approved_hash"]
                    == json!(super::super::spec::approval_hash(
                        &json!({ "target": "api" }),
                        Some(&json!({ "would": "restart api" }))
                    ))
        })
        .times(1)
        .returning(|_, _| {
            Ok(Invocation {
                invocation_id: Some("inv-1".to_string()),
                result: json!({ "restarted": "api" }),
                function_error: None,
            })
        });
    let actions = actions(&pool, executor, true).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    assert_eq!(asked.preview, Some(json!({ "would": "restart api" })));

    answer_as(&actions, &pool, &person(), "Alice", asked.request_id, true)
        .await
        .unwrap();
    let late = answer_as(&actions, &pool, &person(), "alice", asked.request_id, false).await;
    assert!(matches!(late, Err(ActionError::AlreadyAnswered)));
    actions.drain().await;

    let done = actions
        .status(&person(), "req-1", asked.request_id)
        .await
        .unwrap();
    assert_eq!(done.status, "succeeded");
    assert_eq!(done.invocation_id.as_deref(), Some("inv-1"));
    assert_eq!(done.answered_by_login.as_deref(), Some("Alice"));
}

#[sqlx::test]
async fn a_failed_dry_run_asks_nobody(pool: PgPool) {
    let mut executor = MockActionExecutor::new();
    executor.expect_invoke().times(1).returning(|_, _| {
        Ok(Invocation {
            invocation_id: None,
            result: json!({ "error": "no such deployment" }),
            function_error: Some("Unhandled".to_string()),
        })
    });
    let actions = actions(&pool, executor, true).await;

    let refused = actions.request(&sandbox(), "req-1", restart("api")).await;
    assert!(matches!(refused, Err(ActionError::DryRunFailed(_))));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM action_requests")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[sqlx::test]
async fn an_unanswered_request_expires_and_cannot_then_be_approved(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("web"))
        .await
        .unwrap();
    sqlx::query("UPDATE action_requests SET expires_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();

    actions.sweep().await.unwrap();
    assert_eq!(status_of(&pool, asked.request_id).await, "expired");
    let late = answer_as(&actions, &pool, &person(), "alice", asked.request_id, true).await;
    assert!(matches!(late, Err(ActionError::AlreadyAnswered)));
}

#[sqlx::test]
async fn an_approval_while_another_run_is_in_flight_is_refused(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;
    let first = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let second = actions
        .request(&sandbox(), "req-1", restart("web"))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE action_requests SET status = 'running', started_at = now() WHERE request_id = $1",
    )
    .bind(first.request_id)
    .execute(&pool)
    .await
    .unwrap();

    let busy = answer_as(&actions, &pool, &person(), "alice", second.request_id, true).await;
    assert!(matches!(busy, Err(ActionError::Busy(_))));
    assert_eq!(status_of(&pool, second.request_id).await, "pending");
}

#[sqlx::test]
async fn a_decline_landing_after_an_approver_read_the_request_wins(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let read_while_pending = dao::find_request(&pool, asked.request_id)
        .await
        .unwrap()
        .unwrap();
    answer_as(&actions, &pool, &person(), "alice", asked.request_id, false)
        .await
        .unwrap();

    let approval = ActionAnswered {
        request_id: asked.request_id.to_string(),
        outcome: ActionOutcome::Approved,
        answered_by: Some(OWNER.to_string()),
        answered_by_login: Some("alice".to_string()),
        surface: Some("task".to_string()),
    };
    let started = dao::start_run(&pool, &read_while_pending, 1, &approval)
        .await
        .unwrap();
    assert_eq!(started, Err(NotStarted::Closed));
    assert_eq!(status_of(&pool, asked.request_id).await, "declined");
}

#[sqlx::test]
async fn an_answer_to_a_card_showing_other_inputs_is_refused(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let benign = super::super::spec::approval_hash(&json!({ "target": "web" }), None);

    let forged = actions
        .answer(
            &person(),
            "alice",
            "req-1",
            ActionAnswer {
                request_id: asked.request_id,
                shown_hash: &benign,
                approve: true,
                surface: "task",
            },
        )
        .await;
    assert!(matches!(forged, Err(ActionError::Conflict(_))));
    assert_eq!(status_of(&pool, asked.request_id).await, "pending");
}
