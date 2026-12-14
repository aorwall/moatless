//! PostgreSQL tests for an Action request's life: who may request and answer
//! it, what the executor is told, and how a request closes.

use std::sync::Arc;

use moatless_core::config::DeclaredActions;
use moatless_types::access_control::{Isolation, SandboxClearance};
use moatless_types::store::StoreError;
use sqlx::PgPool;

use super::*;
use crate::action::ports::{MockActionExecutor, MockActionNotifier, MockTaskSlackConversations};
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

const CHANNEL: &str = "C0123ABCD";
/// Where `req-1`'s Slack thread starts.
const THREAD: &str = "1699999999.000001";

/// `req-1`'s Slack thread, in the one channel the Action lists.
fn thread() -> SlackConversation {
    SlackConversation {
        connection: "slack-main".to_string(),
        channel: CHANNEL.to_string(),
        thread_ts: Some(THREAD.to_string()),
    }
}

fn catalog(dry_run: bool, slack: bool) -> ActionCatalog {
    let mut approved_by = json!({ "group": "responders" });
    if slack {
        approved_by["slack"] = json!({ "connection": "slack-main", "channels": [CHANNEL] });
    }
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
            "approvedBy": approved_by,
            "expiresAfter": "30m"
        })],
        aws_lambda: moatless_core::config::ActionLambdaConfig {
            role_arn: Some("arn:aws:iam::1:role/invoker".to_string()),
        },
    })
    .unwrap()
}

async fn actions(pool: &PgPool, executor: MockActionExecutor, dry_run: bool) -> Arc<Actions> {
    actions_posting(pool, executor, dry_run, None).await
}

async fn actions_posting(
    pool: &PgPool,
    executor: MockActionExecutor,
    dry_run: bool,
    notifier: Option<MockActionNotifier>,
) -> Arc<Actions> {
    let names_slack = notifier.is_some();
    actions_bound(
        pool,
        executor,
        dry_run,
        names_slack,
        notifier,
        Some(vec![thread()]),
    )
    .await
}

/// `req-1` was opened by a Loop; `manual-1` was not. With `names_slack`, the
/// Action names `approvedBy.slack`. With a `notifier`, Slack ports exist and
/// `req-1` is bound to `held`; `None` fails to read its Bindings.
async fn actions_bound(
    pool: &PgPool,
    executor: MockActionExecutor,
    dry_run: bool,
    names_slack: bool,
    notifier: Option<MockActionNotifier>,
    held: Option<Vec<SlackConversation>>,
) -> Arc<Actions> {
    let slack = names_slack;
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
            catalog: Arc::new(catalog(dry_run, slack)),
            slack: notifier.map(|notifier| {
                let mut conversations = MockTaskSlackConversations::new();
                conversations
                    .expect_of_task()
                    .withf(|task_id| task_id == "req-1")
                    .returning(move |_| {
                        held.clone()
                            .ok_or_else(|| StoreError::new("the Binding store is down"))
                    });
                SlackPorts {
                    notifier: Arc::new(notifier),
                    conversations: Arc::new(conversations),
                }
            }),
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
        feedback_handle: false,
        handles_all_feedback: false,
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
        posted: None,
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
                posted: None,
            },
        )
        .await;
    assert!(matches!(forged, Err(ActionError::Conflict(_))));
    assert_eq!(status_of(&pool, asked.request_id).await, "pending");
}

fn posted() -> PostedNotice {
    PostedNotice {
        connection: "slack-main".to_string(),
        channel: CHANNEL.to_string(),
        ts: "1700000000.000100".to_string(),
    }
}

/// A notifier that posts each pending request once, in `req-1`'s [`thread`].
fn posting_notifier() -> MockActionNotifier {
    let mut notifier = MockActionNotifier::new();
    notifier
        .expect_post()
        .withf(|to, notice| {
            *to == thread()
                && notice.state == NoticeState::Pending
                && notice.reason == "5xx on checkout"
                && notice.approver_group == "responders"
        })
        .times(1)
        .returning(|_, _| Ok(posted()));
    notifier
}

/// Answer from the Slack message `posted`, as a click there does.
async fn click(
    actions: &Arc<Actions>,
    pool: &PgPool,
    login: &str,
    request_id: Uuid,
    approve: bool,
    posted: &PostedNotice,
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
        surface: "slack",
        posted: Some(posted),
    };
    actions.answer(&person(), login, "req-1", answer).await
}

/// Answer as `viewer`, signed in as `login`, without a posted message.
async fn answer_seen_by(
    actions: &Arc<Actions>,
    pool: &PgPool,
    viewer: &ScopeContext,
    login: &str,
    request_id: Uuid,
) -> Result<(), ActionError> {
    let shown_hash: String =
        sqlx::query_scalar("SELECT approval_hash FROM action_requests WHERE request_id = $1")
            .bind(request_id)
            .fetch_optional(pool)
            .await
            .unwrap()
            .unwrap_or_default();
    let answer = ActionAnswer {
        request_id,
        shown_hash: &shown_hash,
        approve: false,
        surface: "slack",
        posted: None,
    };
    actions.answer(viewer, login, "req-1", answer).await
}

/// A Loop's Task is often readable by no responder but as an admin, and a
/// Slack click never carries an admin scope.
#[sqlx::test]
async fn a_group_member_who_cannot_read_the_task_still_answers_its_request(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let responder = ScopeContext::user("responder-2");
    let tasks = TaskCommands::new(Arc::new(crate::task::dao::store_over(&pool)));
    assert!(
        tasks
            .find_by_id("req-1", &responder)
            .await
            .unwrap()
            .is_none(),
        "the responder cannot read the requesting Task"
    );

    let stranger = answer_seen_by(&actions, &pool, &responder, "mallory", asked.request_id).await;
    assert!(
        matches!(stranger, Err(ActionError::TaskNotFound(_))),
        "a non-member who cannot read the Task learns nothing: {stranger:?}"
    );
    let missing = answer_seen_by(&actions, &pool, &responder, "mallory", Uuid::new_v4()).await;
    assert!(
        matches!(missing, Err(ActionError::TaskNotFound(_))),
        "{missing:?}"
    );
    assert_eq!(status_of(&pool, asked.request_id).await, "pending");

    answer_seen_by(&actions, &pool, &responder, "alice", asked.request_id)
        .await
        .unwrap();
    let done = actions
        .status(&person(), "req-1", asked.request_id)
        .await
        .unwrap();
    assert_eq!(done.status, "declined");
    assert_eq!(done.answered_by_login.as_deref(), Some("alice"));
}

#[sqlx::test]
async fn an_action_naming_no_slack_channel_is_never_posted(pool: PgPool) {
    let actions = actions(&pool, MockActionExecutor::new(), false).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let row = dao::find_request(&pool, asked.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.posted(), None);
    assert_eq!(slack_post_shown(&pool).await, None);
}

#[sqlx::test]
async fn an_action_naming_slack_without_slack_ports_shows_no_slack_line(pool: PgPool) {
    let actions = actions_bound(&pool, MockActionExecutor::new(), false, true, None, None).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let row = dao::find_request(&pool, asked.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.posted(), None);
    assert_eq!(
        slack_post_shown(&pool).await,
        None,
        "nothing was looked up, so the card claims neither a post nor a cause"
    );
}

/// What the request's card in its Task says about Slack.
async fn slack_post_shown(pool: &PgPool) -> Option<String> {
    sqlx::query_scalar(
        "SELECT payload->>'slack' FROM conversation_activities \
         WHERE task_id = 'req-1' AND kind = 'action_requested'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn a_request_is_posted_as_a_reply_in_its_tasks_slack_thread(pool: PgPool) {
    let elsewhere = SlackConversation {
        channel: "C0OTHER001".to_string(),
        ..thread()
    };
    // The most recent Binding is outside the listed channels, so the next one
    // is used.
    let actions = actions_bound(
        &pool,
        MockActionExecutor::new(),
        false,
        true,
        Some(posting_notifier()),
        Some(vec![elsewhere, thread()]),
    )
    .await;
    actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    assert_eq!(slack_post_shown(&pool).await.as_deref(), Some("in_thread"));
}

/// Request as `req-1` bound to `held`, and check it is answered in its Task
/// alone and its card says `shown`. The notifier expects no post, so posting
/// anywhere fails the test.
async fn answered_in_its_task_alone(
    pool: &PgPool,
    held: Option<Vec<SlackConversation>>,
    shown: &str,
) {
    let notifier = Some(MockActionNotifier::new());
    let actions = actions_bound(pool, MockActionExecutor::new(), false, true, notifier, held).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let row = dao::find_request(pool, asked.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.posted(), None);
    assert_eq!(slack_post_shown(pool).await.as_deref(), Some(shown));
}

#[sqlx::test]
async fn a_task_with_no_slack_binding_is_answered_in_its_task_alone(pool: PgPool) {
    answered_in_its_task_alone(&pool, Some(vec![]), "not_posted").await;
}

#[sqlx::test]
async fn a_task_whose_bindings_cannot_be_read_is_answered_in_its_task_alone(pool: PgPool) {
    answered_in_its_task_alone(&pool, None, "unresolved").await;
}

#[sqlx::test]
async fn a_task_bound_outside_the_listed_channels_or_app_is_answered_in_its_task_alone(
    pool: PgPool,
) {
    let other_channel = SlackConversation {
        channel: "C0OTHER001".to_string(),
        ..thread()
    };
    let other_app = SlackConversation {
        connection: "slack-other".to_string(),
        ..thread()
    };
    answered_in_its_task_alone(&pool, Some(vec![other_channel, other_app]), "not_posted").await;
}

#[sqlx::test]
async fn a_slack_decline_is_recorded_from_slack_and_takes_the_buttons_away(pool: PgPool) {
    let mut notifier = posting_notifier();
    notifier
        .expect_update()
        .withf(|at, notice| {
            *at == posted()
                && notice.state
                    == NoticeState::Declined {
                        by: "alice".to_string(),
                    }
        })
        .times(1)
        .returning(|_, _| Ok(()));
    let actions = actions_posting(&pool, MockActionExecutor::new(), false, Some(notifier)).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();
    let row = dao::find_request(&pool, asked.request_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.posted(), Some(posted()));

    click(&actions, &pool, "alice", asked.request_id, false, &posted())
        .await
        .unwrap();
    let done = actions
        .status(&person(), "req-1", asked.request_id)
        .await
        .unwrap();
    assert_eq!(done.status, "declined");
    assert_eq!(done.answered_via.as_deref(), Some("slack"));
}

#[sqlx::test]
async fn a_slack_approval_shows_the_run_and_then_its_end(pool: PgPool) {
    let mut executor = MockActionExecutor::new();
    executor
        .expect_invoke()
        .withf(|_, payload| payload["surface"] == json!("slack"))
        .times(1)
        .returning(|_, _| {
            Ok(Invocation {
                invocation_id: Some("inv-1".to_string()),
                result: json!({ "restarted": "api" }),
                function_error: None,
            })
        });
    let mut notifier = posting_notifier();
    let mut order = mockall::Sequence::new();
    for state in [
        NoticeState::Running {
            by: "alice".to_string(),
        },
        NoticeState::Succeeded {
            by: "alice".to_string(),
        },
    ] {
        notifier
            .expect_update()
            .withf(move |at, notice| *at == posted() && notice.state == state)
            .times(1)
            .in_sequence(&mut order)
            .returning(|_, _| Ok(()));
    }
    let actions = actions_posting(&pool, executor, false, Some(notifier)).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();

    click(&actions, &pool, "alice", asked.request_id, true, &posted())
        .await
        .unwrap();
    let again = click(&actions, &pool, "alice", asked.request_id, true, &posted()).await;
    assert!(matches!(again, Err(ActionError::AlreadyAnswered)));
    actions.drain().await;
    assert_eq!(status_of(&pool, asked.request_id).await, "succeeded");
}

#[sqlx::test]
async fn an_expired_slack_request_loses_its_buttons_and_refuses_a_click(pool: PgPool) {
    let mut notifier = posting_notifier();
    notifier
        .expect_update()
        .withf(|_, notice| notice.state == NoticeState::Expired)
        .times(1)
        .returning(|_, _| Ok(()));
    let actions = actions_posting(&pool, MockActionExecutor::new(), false, Some(notifier)).await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("web"))
        .await
        .unwrap();
    sqlx::query("UPDATE action_requests SET expires_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();

    actions.sweep().await.unwrap();
    let late = click(&actions, &pool, "alice", asked.request_id, true, &posted()).await;
    assert!(matches!(late, Err(ActionError::AlreadyAnswered)));
}

#[sqlx::test]
async fn a_click_from_an_outsider_another_message_or_another_hash_is_refused(pool: PgPool) {
    let actions = actions_posting(
        &pool,
        MockActionExecutor::new(),
        false,
        Some(posting_notifier()),
    )
    .await;
    let asked = actions
        .request(&sandbox(), "req-1", restart("api"))
        .await
        .unwrap();

    let outsider = click(
        &actions,
        &pool,
        "mallory",
        asked.request_id,
        true,
        &posted(),
    )
    .await;
    assert!(matches!(outsider, Err(ActionError::Forbidden(_))));

    let elsewhere = PostedNotice {
        ts: "1700000000.999999".to_string(),
        ..posted()
    };
    let other_message = click(&actions, &pool, "alice", asked.request_id, true, &elsewhere).await;
    assert!(matches!(other_message, Err(ActionError::Conflict(_))));

    let benign = super::super::spec::approval_hash(&json!({ "target": "web" }), None);
    let other_hash = actions
        .answer(
            &person(),
            "alice",
            "req-1",
            ActionAnswer {
                request_id: asked.request_id,
                shown_hash: &benign,
                approve: true,
                surface: "slack",
                posted: Some(&posted()),
            },
        )
        .await;
    assert!(matches!(other_hash, Err(ActionError::Conflict(_))));
    assert_eq!(status_of(&pool, asked.request_id).await, "pending");
}
