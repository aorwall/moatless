//! An agent's settle: applied by the turn's own end, dropped by whatever still
//! waits, and open only to the Task's agent and the ones above it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use moatless_ports::sandbox::{AgentStopOutcome, SandboxLifecycle, SandboxOpError};
use moatless_types::access_control::ScopeContext;
use moatless_types::activity::{SecretRequested, TaskRequested};
use moatless_types::sandbox::{ArchiveRetention, SandboxDesiredState, SandboxStopReason};
use moatless_types::secret::{SecretKind, SecretLifetime, SecretScope};
use moatless_types::task::{TaskRelationType, TurnStatus};
use moatless_workspaces::test_support::make_repository_row;

use super::*;
use crate::message::test_support::{acknowledge_messages, queue_named};
use crate::task::agent_settle::{SettleCaller, settle_as_agent};
use crate::task::dao::{TaskDao, store_over};
use crate::task::error::TaskError;
use crate::task::operations::TaskCommands;
use crate::task::relations::TaskRelation;
use crate::task::test_support::{make_task_row, seed_relation, seed_task};
use crate::task_turn::dao::{PgTaskTurnDao, TaskTurnDao};
use crate::task_turn::models::{TurnStateEvent, TurnTransition};
use moatless_api_schemas::task::SettleTiming;

const USER: &str = "user-1";

async fn seed(pool: &PgPool, task_ids: &[&str]) {
    let repo = make_repository_row("repo-1", USER);
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .unwrap();
    for task_id in task_ids {
        seed_task(pool, &make_task_row(task_id, USER))
            .await
            .unwrap();
        store_over(pool).follow_task(USER, task_id).await.unwrap();
    }
}

/// Open the next turn of `task_id`, as its sandbox's first signal does.
async fn start_turn(pool: &PgPool, task_id: &str, run_id: &str) -> i32 {
    PgTaskTurnDao(pool.clone())
        .resolve_turn_for_run(task_id, run_id)
        .await
        .unwrap()
}

async fn end_turn_with(
    pool: &PgPool,
    task_id: &str,
    turn_number: i32,
    status: TurnStatus,
    payload: Value,
) {
    apply_end(pool, "agent", task_id, turn_number, status, payload).await;
}

async fn apply_end(
    pool: &PgPool,
    event_type: &str,
    task_id: &str,
    turn_number: i32,
    status: TurnStatus,
    payload: Value,
) {
    PgTaskTurnDao(pool.clone())
        .apply_ingress_event(&TurnStateEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            task_id: task_id.to_string(),
            event_type: event_type.to_string(),
            sub_type: status.as_str().to_string(),
            is_error: status == TurnStatus::Error,
            agent_profile: None,
            turn_number,
            payload,
            timestamp: "2026-12-24T00:00:00.000Z".to_string(),
            transition: TurnTransition::Terminal(status),
        })
        .await
        .unwrap();
}

async fn complete(pool: &PgPool, task_id: &str, turn_number: i32) {
    let payload = json!({ "is_error": false });
    end_turn_with(pool, task_id, turn_number, TurnStatus::Completed, payload).await;
}

async fn ask(pool: &PgPool, task_id: &str) -> AgentSettle {
    store_over(pool)
        .request_agent_settle(task_id, Utc::now())
        .await
        .unwrap()
}

/// `t1` with turn 1 running, whose agent asked to settle it.
async fn asked_in_turn_one(pool: &PgPool) {
    seed(pool, &["t1"]).await;
    assert_eq!(start_turn(pool, "t1", "run-1").await, 1);
    assert_eq!(
        ask(pool, "t1").await,
        AgentSettle::AtTurnEnd { kept_open_for: 0 }
    );
}

async fn settled(pool: &PgPool, task_id: &str) -> bool {
    store_over(pool)
        .get_settled_since_map(&[task_id.to_string()])
        .await
        .unwrap()
        .contains_key(task_id)
}

async fn request_left(pool: &PgPool, task_id: &str) -> Option<i32> {
    sqlx::query_scalar("SELECT agent_settle_turn FROM tasks WHERE task_id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn sandbox_to_stop(pool: &PgPool, task_id: &str) -> Option<String> {
    store_over(pool)
        .sandbox_to_stop_when_done(task_id)
        .await
        .unwrap()
}

/// The request is a column, so nothing of the process that took it is needed
/// at the turn's end: every read and write here builds its own store.
#[sqlx::test]
async fn the_turns_end_settles_it_and_offers_its_sandbox(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    assert!(!settled(&pool, "t1").await, "not while the turn runs");
    assert_eq!(sandbox_to_stop(&pool, "t1").await, None);

    complete(&pool, "t1", 1).await;

    assert!(settled(&pool, "t1").await);
    assert!(store_over(&pool).is_settled_for(USER, "t1").await.unwrap());
    assert_eq!(sandbox_to_stop(&pool, "t1").await.as_deref(), Some("t1"));
}

#[sqlx::test]
async fn a_turn_end_nobody_asked_about_settles_nothing(pool: PgPool) {
    seed(&pool, &["t1"]).await;
    start_turn(&pool, "t1", "run-1").await;

    complete(&pool, "t1", 1).await;

    assert!(!settled(&pool, "t1").await);
    assert_eq!(sandbox_to_stop(&pool, "t1").await, None);
}

async fn assert_dropped(pool: &PgPool, why: &str) {
    assert!(!settled(pool, "t1").await, "{why}");
    assert_eq!(request_left(pool, "t1").await, None, "{why}");
}

#[sqlx::test]
async fn a_failed_turn_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    end_turn_with(&pool, "t1", 1, TurnStatus::Error, json!({})).await;
    assert_dropped(&pool, "agent.error").await;
}

#[sqlx::test]
async fn a_completion_that_reports_an_error_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let payload = json!({ "is_error": true });
    end_turn_with(&pool, "t1", 1, TurnStatus::Completed, payload).await;
    assert_dropped(&pool, "is_error").await;
}

#[sqlx::test]
async fn a_stopped_turn_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    end_turn_with(&pool, "t1", 1, TurnStatus::Stopped, json!({})).await;
    assert_dropped(&pool, "agent.stopped").await;
}

#[sqlx::test]
async fn a_turn_leaving_background_commands_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let payload = json!({ "is_error": false, "backgroundCommands": 1 });
    end_turn_with(&pool, "t1", 1, TurnStatus::Completed, payload).await;
    assert_dropped(&pool, "a command wakes it again").await;
}

#[sqlx::test]
async fn a_turn_the_reaper_closes_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    PgTaskTurnDao(pool.clone())
        .project_turn(
            "t1",
            1,
            None,
            TurnTransition::Terminal(TurnStatus::Completed),
            Utc::now(),
        )
        .await
        .unwrap();
    assert_dropped(&pool, "no event reported the end").await;
}

#[sqlx::test]
async fn an_interrupted_turn_keeps_it_until_the_turn_resumes_and_ends(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    PgTaskTurnDao(pool.clone())
        .project_turn("t1", 1, None, TurnTransition::Interrupted, Utc::now())
        .await
        .unwrap();
    assert_eq!(request_left(&pool, "t1").await, Some(1));

    complete(&pool, "t1", 1).await;

    assert!(settled(&pool, "t1").await);
}

#[sqlx::test]
async fn a_message_already_waiting_drops_it_at_the_turns_end(pool: PgPool) {
    seed(&pool, &["t1"]).await;
    start_turn(&pool, "t1", "run-1").await;
    queue_named(&pool, "t1", "m1", "one more thing").await;
    assert_eq!(
        ask(&pool, "t1").await,
        AgentSettle::AtTurnEnd { kept_open_for: 0 }
    );

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "a queued message is owed a turn").await;
}

/// Taken by the running turn before it ended, so nothing waits at the end.
#[sqlx::test]
async fn a_message_steered_into_the_turn_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let id = queue_named(&pool, "t1", "m1", "wait, also this").await;
    assert_eq!(request_left(&pool, "t1").await, None);
    acknowledge_messages(&pool, "t1", &[id], "run-1", 1)
        .await
        .unwrap();

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "a message arrived").await;
}

#[sqlx::test]
async fn an_unsettle_during_the_turn_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    store_over(&pool).unsettle_task(USER, "t1").await.unwrap();

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "a person unsettled it").await;
}

#[sqlx::test]
async fn an_unanswered_question_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    sqlx::query(
        "INSERT INTO conversation_activities \
             (activity_id, task_id, position, message_uuid, kind, status, tool_use_id, summary, \
              frozen) \
         VALUES (gen_random_uuid(), 't1', 1, gen_random_uuid(), 'tool_call', 'in_progress', \
                 'call-1', $1, true)",
    )
    .bind(QUESTION_TOOL)
    .execute(&pool)
    .await
    .unwrap();

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "a question").await;
}

#[sqlx::test]
async fn a_task_request_waiting_for_a_person_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let request_id = uuid::Uuid::new_v4();
    let asked = TaskRequested {
        request_id: request_id.to_string(),
        workspace: "prod-logs".to_string(),
        message: "Why?".to_string(),
        reason: String::new(),
        requested_by: "bot".to_string(),
    };
    crate::task_request::dao::create(&pool, request_id, "t1", &asked)
        .await
        .unwrap();

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "a task request").await;
}

/// Its answer is held for a person only after the turn's end commits.
#[sqlx::test]
async fn a_requested_task_with_an_open_link_stays_open(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    seed_task(&pool, &make_task_row("requester", USER))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO task_requests (request_id, requester_task_id, workspace, message, \
             requested_by, status, target_task_id, link_expires_at) \
         VALUES (gen_random_uuid(), 'requester', 'ws', 'why', 'bot', 'approved', 't1', \
                 now() + interval '1 hour')",
    )
    .execute(&pool)
    .await
    .unwrap();

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "its answer waits for release").await;
}

#[sqlx::test]
async fn an_action_request_waiting_for_approval_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    sqlx::query(
        "INSERT INTO action_requests (request_id, requester_task_id, action, inputs, \
             requested_by, approval_hash, expires_at) \
         VALUES (gen_random_uuid(), 't1', 'restart', '{}', 'bot', 'h', \
                 now() + interval '1 hour')",
    )
    .execute(&pool)
    .await
    .unwrap();

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "an action request").await;
}

#[sqlx::test]
async fn an_unanswered_secret_request_drops_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let asked = SecretRequested {
        request_id: uuid::Uuid::new_v4().to_string(),
        key: "TOKEN".to_string(),
        scope: SecretScope::Task,
        kind: SecretKind::Env,
        lifetime: Some(SecretLifetime::Turn),
        label: "TOKEN".to_string(),
        reason: "to deploy".to_string(),
        requested_by: USER.to_string(),
        hosts: Vec::new(),
    };
    crate::secret_request::dao::create(&pool, "t1", &asked)
        .await
        .unwrap();

    complete(&pool, "t1", 1).await;

    assert_dropped(&pool, "a secret request").await;
}

/// A Loop's run that settles without its result would hide the failure the
/// Loop counts.
#[sqlx::test]
async fn an_owed_output_drops_it_and_a_submitted_one_does_not(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    sqlx::query("UPDATE task_turns SET output_schema = '{}' WHERE task_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    complete(&pool, "t1", 1).await;
    assert_dropped(&pool, "the output is owed").await;

    start_turn(&pool, "t1", "run-2").await;
    ask(&pool, "t1").await;
    sqlx::query(
        "UPDATE task_turns SET output = '{\"ok\":true}', output_submitted_at = now() \
          WHERE task_id = 't1' AND turn_number = 1",
    )
    .execute(&pool)
    .await
    .unwrap();
    complete(&pool, "t1", 2).await;

    assert!(settled(&pool, "t1").await);
    let output: Value = sqlx::query_scalar(
        "SELECT output FROM task_turns WHERE task_id = 't1' AND turn_number = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(output, json!({ "ok": true }), "settling keeps the result");
}

#[sqlx::test]
async fn an_opted_out_or_pinned_follower_keeps_it_open(pool: PgPool) {
    seed(&pool, &["t1"]).await;
    let store = store_over(&pool);
    for user in ["user-2", "user-3"] {
        store.follow_task(user, "t1").await.unwrap();
    }
    store
        .set_auto_settle("user-2", "t1", false, Utc::now())
        .await
        .unwrap();
    store
        .pin_task("user-3", "t1", None, Utc::now())
        .await
        .unwrap();
    start_turn(&pool, "t1", "run-1").await;
    assert_eq!(
        ask(&pool, "t1").await,
        AgentSettle::AtTurnEnd { kept_open_for: 2 }
    );

    complete(&pool, "t1", 1).await;

    assert!(store.is_settled_for(USER, "t1").await.unwrap());
    assert!(!store.is_settled_for("user-2", "t1").await.unwrap());
    assert!(!store.is_settled_for("user-3", "t1").await.unwrap());
    assert!(!settled(&pool, "t1").await);
    assert_eq!(sandbox_to_stop(&pool, "t1").await, None);
}

#[sqlx::test]
async fn a_message_brings_a_settled_task_back(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    complete(&pool, "t1", 1).await;

    queue_named(&pool, "t1", "m1", "thanks, now this").await;

    assert_dropped(&pool, "new activity").await;
    assert_eq!(sandbox_to_stop(&pool, "t1").await, None);

    start_turn(&pool, "t1", "run-2").await;
    complete(&pool, "t1", 2).await;
    assert!(!settled(&pool, "t1").await, "the request was for turn 1");
}

#[sqlx::test]
async fn a_redelivered_end_does_not_settle_it_again(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    complete(&pool, "t1", 1).await;
    store_over(&pool).unsettle_task(USER, "t1").await.unwrap();

    complete(&pool, "t1", 1).await;

    assert!(!settled(&pool, "t1").await);
}

#[sqlx::test]
async fn a_shared_sandbox_is_left_to_its_other_members(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let mut sibling = make_task_row("t2", USER);
    sibling.sandbox_id = Some("t1".to_string());
    seed_task(&pool, &sibling).await.unwrap();

    complete(&pool, "t1", 1).await;

    assert!(settled(&pool, "t1").await);
    assert_eq!(sandbox_to_stop(&pool, "t1").await, None);
}

#[sqlx::test]
async fn a_closed_task_has_nothing_to_settle(pool: PgPool) {
    seed(&pool, &["t1"]).await;
    sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(ask(&pool, "t1").await, AgentSettle::Closed);
}

/// Records the stops, on a channel so a detached one can be awaited.
struct StopRecorder(Mutex<Option<tokio::sync::oneshot::Sender<String>>>);

#[async_trait::async_trait]
impl SandboxLifecycle for StopRecorder {
    async fn start(&self, _task_id: &str) -> Result<(), SandboxOpError> {
        unreachable!("a settle starts no sandbox")
    }
    async fn stop(&self, task_id: &str, _reason: SandboxStopReason) -> Result<(), SandboxOpError> {
        let stopped = self.0.lock().unwrap().take().expect("one stop");
        stopped.send(task_id.to_string()).unwrap();
        Ok(())
    }
    async fn stop_agent(
        &self,
        _task_id: &str,
        _reason: SandboxStopReason,
        _run_id: Option<&str>,
    ) -> AgentStopOutcome {
        unreachable!("a settle stops no agent")
    }
    async fn remove(
        &self,
        _task_id: &str,
        _retention: ArchiveRetention,
    ) -> Result<(), SandboxOpError> {
        unreachable!("a settle removes no sandbox")
    }
    async fn archive_storage(&self, _task_id: &str) -> Result<(), SandboxOpError> {
        unreachable!("a settle archives no storage")
    }
    async fn stopped_with_storage(
        &self,
        _task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, SandboxOpError> {
        unreachable!("a settle lists no sandboxes")
    }
    async fn desired_state(&self, _task_id: &str) -> Result<SandboxDesiredState, SandboxOpError> {
        unreachable!("a settle reads no desired state")
    }
}

/// `settle_as_agent` from `caller`'s Sandbox, and the Sandbox it stopped.
async fn settle_from(
    pool: &PgPool,
    caller: SettleCaller<'_>,
    task_id: &str,
) -> (
    Result<moatless_api_schemas::task::SettleTaskResponse, TaskError>,
    tokio::sync::oneshot::Receiver<String>,
) {
    let (sender, stopped) = tokio::sync::oneshot::channel();
    let sandbox = Arc::new(StopRecorder(Mutex::new(Some(sender))));
    let tasks = Arc::new(TaskCommands::new(Arc::new(store_over(pool))));
    let scope = ScopeContext::new(USER.to_string(), false);
    let outcome = settle_as_agent(&tasks, sandbox, &scope, caller, task_id).await;
    (outcome, stopped)
}

fn agent_of(sandbox: &str) -> SettleCaller<'_> {
    SettleCaller {
        sandbox: Some(sandbox),
        task_id: None,
    }
}

async fn seed_family(pool: &PgPool) {
    seed(pool, &["parent", "child", "grandchild", "stranger"]).await;
    for (from, to) in [("child", "parent"), ("grandchild", "child")] {
        let relation = TaskRelation::new(from, to, TaskRelationType::CreatedBy, json!({}));
        seed_relation(pool, &relation).await.unwrap();
    }
}

#[sqlx::test]
async fn an_agent_settles_itself_and_what_it_created_alone(pool: PgPool) {
    seed_family(&pool).await;

    for target in ["child", "grandchild"] {
        let (outcome, stopped) = settle_from(&pool, agent_of("child"), target).await;
        assert_eq!(outcome.unwrap().settles, SettleTiming::Now, "{target}");
        assert_eq!(stopped.await.unwrap(), target);
        assert!(settled(&pool, target).await, "{target}");
    }
    for target in ["parent", "stranger"] {
        let (outcome, _) = settle_from(&pool, agent_of("child"), target).await;
        assert!(matches!(outcome, Err(TaskError::Forbidden(_))), "{target}");
        assert!(!settled(&pool, target).await, "{target}");
    }
}

#[sqlx::test]
async fn a_running_child_settles_when_its_own_turn_ends(pool: PgPool) {
    seed_family(&pool).await;
    start_turn(&pool, "child", "run-1").await;

    let (outcome, _) = settle_from(&pool, agent_of("parent"), "child").await;
    assert_eq!(outcome.unwrap().settles, SettleTiming::AtTurnEnd);
    assert!(!settled(&pool, "child").await);

    complete(&pool, "child", 1).await;
    assert!(settled(&pool, "child").await);
}

#[sqlx::test]
async fn an_idle_child_with_a_message_waiting_is_refused(pool: PgPool) {
    seed_family(&pool).await;
    queue_named(&pool, "child", "m1", "start here").await;

    let (outcome, _) = settle_from(&pool, agent_of("parent"), "child").await;

    assert!(matches!(outcome, Err(TaskError::Conflict(_))));
    assert_dropped_from(&pool, "child").await;
}

/// The parent is refused while `child`'s last turn ended this way.
async fn assert_last_turn_holds_child(pool: &PgPool, status: TurnStatus, payload: Value) {
    seed_family(pool).await;
    start_turn(pool, "child", "run-1").await;
    end_turn_with(pool, "child", 1, status, payload).await;

    assert_eq!(
        ask(pool, "child").await,
        AgentSettle::Held(SettleHold::LastTurn)
    );
    assert_dropped_from(pool, "child").await;

    start_turn(pool, "child", "run-2").await;
    complete(pool, "child", 2).await;
    assert_eq!(
        ask(pool, "child").await,
        AgentSettle::Settled { kept_open_for: 0 }
    );
}

#[sqlx::test]
async fn an_idle_child_whose_last_turn_failed_is_refused(pool: PgPool) {
    assert_last_turn_holds_child(&pool, TurnStatus::Error, json!({})).await;
}

#[sqlx::test]
async fn an_idle_child_whose_last_turn_was_stopped_is_refused(pool: PgPool) {
    assert_last_turn_holds_child(&pool, TurnStatus::Stopped, json!({})).await;
}

/// The command may have exited since, with its wake not yet delivered.
#[sqlx::test]
async fn an_idle_child_whose_last_turn_left_commands_is_refused(pool: PgPool) {
    let payload = json!({ "is_error": false, "backgroundCommands": 1 });
    assert_last_turn_holds_child(&pool, TurnStatus::Completed, payload).await;
}

#[sqlx::test]
async fn an_idle_child_with_a_command_running_is_refused(pool: PgPool) {
    seed_family(&pool).await;
    start_turn(&pool, "child", "run-1").await;
    complete(&pool, "child", 1).await;
    sqlx::query("INSERT INTO task_running_commands (task_id, running) VALUES ('child', 1)")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        ask(&pool, "child").await,
        AgentSettle::Held(SettleHold::Command)
    );
    assert_dropped_from(&pool, "child").await;
}

/// `record_change` locks the one listing counter row, so a turn's end has to
/// take the conversation row first, as `allocate_turn` does: a settle recorded
/// before it deadlocks the two. A `taskTurn` event, because an `agent` one
/// projects a Message and so takes the conversation row either way.
#[sqlx::test]
async fn a_settling_turn_end_waits_for_the_conversation_before_the_listing(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let mut other = pool.begin().await.unwrap();
    moatless_core::change_feed::conversation::record_session_change(&mut other, "t1")
        .await
        .unwrap();
    let ending = tokio::spawn({
        let pool = pool.clone();
        async move {
            apply_end(&pool, "taskTurn", "t1", 1, TurnStatus::Completed, json!({})).await;
        }
    });
    // Until the turn's end is blocked on the row `other` holds.
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                             WHERE datname = current_database() AND wait_event_type = 'Lock')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if waiting {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    moatless_core::change_feed::listing::record_change(&mut other, "t1")
        .await
        .expect("the turn's end holds the listing counter");
    other.commit().await.unwrap();
    ending.await.unwrap();

    assert!(settled(&pool, "t1").await);
}

async fn assert_dropped_from(pool: &PgPool, task_id: &str) {
    assert!(!settled(pool, task_id).await);
    assert_eq!(request_left(pool, task_id).await, None);
}

#[sqlx::test]
async fn a_member_of_a_shared_sandbox_acts_as_itself(pool: PgPool) {
    seed_family(&pool).await;
    let mut member = make_task_row("member", USER);
    member.sandbox_id = Some("parent".to_string());
    seed_task(&pool, &member).await.unwrap();
    let relation = TaskRelation::new("member", "parent", TaskRelationType::CreatedBy, json!({}));
    seed_relation(&pool, &relation).await.unwrap();
    let as_member = || SettleCaller {
        sandbox: Some("parent"),
        task_id: Some("member"),
    };

    let (outcome, _) = settle_from(&pool, as_member(), "parent").await;
    assert!(matches!(outcome, Err(TaskError::Forbidden(_))));
    let (outcome, _) = settle_from(&pool, as_member(), "member").await;
    assert!(outcome.is_ok());

    let elsewhere = SettleCaller {
        sandbox: Some("child"),
        task_id: Some("stranger"),
    };
    let (outcome, _) = settle_from(&pool, elsewhere, "stranger").await;
    assert!(
        matches!(outcome, Err(TaskError::Forbidden(_))),
        "a Task on another Sandbox is not the caller"
    );
}

#[sqlx::test]
async fn a_person_and_an_unreadable_task_are_refused(pool: PgPool) {
    seed_family(&pool).await;
    let person = SettleCaller {
        sandbox: None,
        task_id: None,
    };
    let (outcome, _) = settle_from(&pool, person, "child").await;
    assert!(matches!(outcome, Err(TaskError::Forbidden(_))));

    let mut foreign = make_task_row("foreign", "user-9");
    foreign.visibility = crate::task::models::Visibility::Private;
    seed_task(&pool, &foreign).await.unwrap();
    let (outcome, _) = settle_from(&pool, agent_of("child"), "foreign").await;
    assert!(matches!(outcome, Err(TaskError::NotFound(_))));
}

/// A follower whose snooze is running keeps the thread asleep, not settled.
#[sqlx::test]
async fn a_snoozing_follower_keeps_it(pool: PgPool) {
    asked_in_turn_one(&pool).await;
    let now = Utc::now();
    store_over(&pool)
        .snooze_task(USER, "t1", now + Duration::hours(2), now)
        .await
        .unwrap();

    complete(&pool, "t1", 1).await;

    assert!(!store_over(&pool).is_settled_for(USER, "t1").await.unwrap());
}
