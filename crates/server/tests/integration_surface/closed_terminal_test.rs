#![cfg(feature = "db-tests")]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests fail by panicking"
)]
//! Integration tests for "Closed is terminal against automated re-open" (Fix
//! A).
//!
//! Covers:
//! - `TaskDao::update_status_if_not_closed` — race-safe conditional flip.
//! - The three agent terminal handlers (`completed` / `stopped` / `error`) do
//!   not resurrect a `Closed` task to `Open`.
//! - A `created_by` child's completion or error notices its parent once.
//! - Regression: see `reconcile_error_keeps_closed_and_says_nothing`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::common;

use moatless_backend::event_handler::agent_handlers::{
    handle_agent_completed, handle_agent_error, handle_agent_started, handle_agent_stopped,
    handle_sandbox_fatal,
};
use moatless_backend::loop_failures::turn_completed;
use moatless_backend::state::AppState;
use moatless_ports::sandbox::SandboxWaker;
use moatless_tasks::activities::mapping::ConversationWrite;
use moatless_tasks::agent_event::AgentEvent;
use moatless_tasks::message::models::MessageRole;
use moatless_tasks::message::models::MessageType;
use moatless_tasks::message::test_support as message_fixtures;
use moatless_tasks::task::agent_settle::{SettleCaller, settle_as_agent};
use moatless_tasks::task::creation::PREFLIGHT_FAILED;
use moatless_tasks::task::models::TaskPatch;
use moatless_tasks::task::models::TaskStatus;
use moatless_tasks::task::relations::TaskRelation;
use moatless_tasks::task::relations::TaskRelationType;
use moatless_tasks::task::schemas::SettleTiming;
use moatless_tasks::task::test_support as task_fixtures;
use moatless_tasks::task_turn::models::{TurnStateEvent, TurnTransition};
use moatless_tasks::task_turn::test_support::apply_ingress_event;
use moatless_types::task::TurnStatus;
use moatless_workspaces::compose;
use sqlx::PgPool;

use common::{make_message_row, make_repository_row, make_task_row, test_app_state, user_scope};

/// Seed a repo + task with the given status and return an `AppState`.
async fn seed_with_status(pool: &PgPool, task_id: &str, status: TaskStatus) {
    let repo = make_repository_row("repo-1", "user-1");
    compose::seed_repository(pool, &repo).await.unwrap();
    let task = make_task_row(task_id, "user-1");
    task_fixtures::seed_task(pool, &task).await.unwrap();
    if status != TaskStatus::Open {
        moatless_tasks::task::test_support::patch_task(
            pool,
            task_id,
            &TaskPatch {
                status: Some(status),
                ..Default::default()
            },
            &user_scope("user-1"),
        )
        .await
        .unwrap();
    }
}

async fn seed_task_pair_with_created_by(pool: &PgPool, parent_task_id: &str, child_task_id: &str) {
    let repo = make_repository_row("repo-1", "user-1");
    compose::seed_repository(pool, &repo).await.unwrap();
    task_fixtures::seed_task(pool, &make_task_row(parent_task_id, "user-1"))
        .await
        .unwrap();
    task_fixtures::seed_task(pool, &make_task_row(child_task_id, "user-1"))
        .await
        .unwrap();

    let relation = TaskRelation::new(
        child_task_id,
        parent_task_id,
        TaskRelationType::CreatedBy,
        serde_json::json!({}),
    );
    moatless_tasks::task::test_support::seed_relation(pool, &relation)
        .await
        .unwrap();
}

/// Open the child's turn as one its parent's message triggered.
async fn seed_turn_triggered_by(pool: &PgPool, task_id: &str, turn_number: i32, trigger: &str) {
    sqlx::query(
        "INSERT INTO task_turns (task_id, turn_number, triggered_by_task_id, trigger_decided) \
         VALUES ($1, $2, $3, true)",
    )
    .bind(task_id)
    .bind(turn_number)
    .bind(trigger)
    .execute(pool)
    .await
    .unwrap();
}

async fn status_of(pool: &PgPool, task_id: &str) -> TaskStatus {
    task_fixtures::find_task(pool, task_id, &user_scope("user-1"))
        .await
        .unwrap()
        .expect("task present")
        .status
}

async fn visible_parent_texts(pool: &PgPool, parent_task_id: &str) -> Vec<String> {
    let (messages, _, _) = message_fixtures::messages_for(pool, parent_task_id)
        .await
        .unwrap();
    messages
        .into_iter()
        .filter(|m| m.message_type == MessageType::User)
        .filter_map(|m| m.message_text)
        .collect()
}

fn terminal_event(
    event_id: &str,
    task_id: &str,
    sub_type: &str,
    payload: serde_json::Value,
) -> AgentEvent {
    let value = serde_json::json!({
        "eventId": event_id,
        "type": "agent",
        "subType": sub_type,
        "taskId": task_id,
        "timestamp": "2026-04-30T00:00:00.000Z",
        "isError": sub_type == "error",
        "agentProfile": "claude-code",
        "turnNumber": 1,
        "payload": payload,
    });
    serde_json::from_value(value).unwrap()
}

// =========================================================================
// update_status_if_not_closed (DAO)
// =========================================================================

#[sqlx::test]
async fn update_status_if_not_closed_noop_on_closed(pool: PgPool) {
    seed_with_status(&pool, "task-closed", TaskStatus::Closed).await;

    let changed = moatless_tasks::task::test_support::set_status_if_open(
        &pool,
        "task-closed",
        TaskStatus::Open,
        &user_scope("user-1"),
    )
    .await
    .unwrap();

    assert!(!changed, "a closed task must not be flipped");
    assert_eq!(status_of(&pool, "task-closed").await, TaskStatus::Closed);
}

#[sqlx::test]
async fn update_status_if_not_closed_flips_open_and_error(pool: PgPool) {
    // Open → Open still matches the predicate (status <> 'closed').
    seed_with_status(&pool, "task-open", TaskStatus::Open).await;
    assert!(
        moatless_tasks::task::test_support::set_status_if_open(
            &pool,
            "task-open",
            TaskStatus::Open,
            &user_scope("user-1"),
        )
        .await
        .unwrap()
    );
    assert_eq!(status_of(&pool, "task-open").await, TaskStatus::Open);

    // Error → Open flips (preserves the start_task-from-Error path).
    moatless_tasks::task::test_support::patch_task(
        &pool,
        "task-open",
        &TaskPatch {
            status: Some(TaskStatus::Error),
            ..Default::default()
        },
        &user_scope("user-1"),
    )
    .await
    .unwrap();
    assert!(
        moatless_tasks::task::test_support::set_status_if_open(
            &pool,
            "task-open",
            TaskStatus::Open,
            &user_scope("user-1"),
        )
        .await
        .unwrap()
    );
    assert_eq!(status_of(&pool, "task-open").await, TaskStatus::Open);
}

// =========================================================================
// Terminal handlers keep a Closed task closed
// =========================================================================

/// Regression: a create that errored and was then started kept `Error` for its
/// whole first run, hiding it from the T3 sidebar while its agent worked.
#[sqlx::test]
async fn started_reopens_errored_task(pool: PgPool) {
    seed_with_status(&pool, "task-r", TaskStatus::Error).await;
    let state = test_app_state(pool.clone());

    let event = terminal_event("evt-r", "task-r", "started", serde_json::json!({}));
    handle_agent_started(&state.tasks, &event).await;

    assert_eq!(status_of(&pool, "task-r").await, TaskStatus::Open);
}

#[sqlx::test]
async fn started_does_not_reopen_closed_task(pool: PgPool) {
    seed_with_status(&pool, "task-rc", TaskStatus::Closed).await;
    let state = test_app_state(pool.clone());

    let event = terminal_event("evt-rc", "task-rc", "started", serde_json::json!({}));
    handle_agent_started(&state.tasks, &event).await;

    assert_eq!(status_of(&pool, "task-rc").await, TaskStatus::Closed);
}

#[sqlx::test]
async fn completed_does_not_reopen_closed_task(pool: PgPool) {
    seed_with_status(&pool, "task-c", TaskStatus::Closed).await;
    let state = test_app_state(pool.clone());

    let event = terminal_event(
        "evt-c",
        "task-c",
        "completed",
        serde_json::json!({ "is_error": false, "total_cost_usd": 0.01 }),
    );
    handle_agent_completed(&state, &event).await;

    assert_eq!(status_of(&pool, "task-c").await, TaskStatus::Closed);
}

#[sqlx::test]
async fn stopped_does_not_reopen_closed_task(pool: PgPool) {
    seed_with_status(&pool, "task-s", TaskStatus::Closed).await;
    let state = test_app_state(pool.clone());

    let event = terminal_event("evt-s", "task-s", "stopped", serde_json::json!({}));
    handle_agent_stopped(&state, &event).await;

    assert_eq!(status_of(&pool, "task-s").await, TaskStatus::Closed);
}

#[sqlx::test]
async fn error_does_not_reopen_closed_task(pool: PgPool) {
    seed_with_status(&pool, "task-e", TaskStatus::Closed).await;
    let state = test_app_state(pool.clone());

    let event = terminal_event(
        "evt-e",
        "task-e",
        "error",
        serde_json::json!({ "error": "boom" }),
    );
    handle_agent_error(&(&state).into(), &event).await;

    assert_eq!(status_of(&pool, "task-e").await, TaskStatus::Closed);
}

#[sqlx::test]
async fn completed_reopens_an_open_task(pool: PgPool) {
    // Control: the same handler still (re)opens a non-closed task.
    seed_with_status(&pool, "task-o", TaskStatus::Error).await;
    let state = test_app_state(pool.clone());

    let event = terminal_event(
        "evt-o",
        "task-o",
        "completed",
        serde_json::json!({ "is_error": false }),
    );
    handle_agent_completed(&state, &event).await;

    assert_eq!(status_of(&pool, "task-o").await, TaskStatus::Open);
}

fn sandbox_error_event(event_id: &str, task_id: &str, lifecycle_event: &str) -> AgentEvent {
    let value = serde_json::json!({
        "eventId": event_id,
        "type": "sandbox",
        "subType": "error",
        "taskId": task_id,
        "timestamp": "2026-04-30T00:00:00.000Z",
        "isError": true,
        "payload": { "message": "refused", "lifecycleEvent": lifecycle_event },
    });
    serde_json::from_value(value).unwrap()
}

#[sqlx::test]
async fn preflight_failure_keeps_task_errored(pool: PgPool) {
    seed_with_status(&pool, "task-p", TaskStatus::Error).await;
    let state = test_app_state(pool.clone());

    let event = sandbox_error_event("evt-p", "task-p", PREFLIGHT_FAILED);
    handle_sandbox_fatal(&(&state).into(), &event).await;

    assert_eq!(status_of(&pool, "task-p").await, TaskStatus::Error);
}

#[sqlx::test]
async fn sandbox_crash_reopens_errored_task(pool: PgPool) {
    // Control: a crash under a run still returns the task to Open.
    seed_with_status(&pool, "task-f", TaskStatus::Error).await;
    let state = test_app_state(pool.clone());

    let event = sandbox_error_event("evt-f", "task-f", "fatal");
    handle_sandbox_fatal(&(&state).into(), &event).await;

    assert_eq!(status_of(&pool, "task-f").await, TaskStatus::Open);
}

async fn set_sandbox_running(pool: &PgPool, task_id: &str) {
    sqlx::query(
        "UPDATE sandboxes SET desired_state = 'running', desired_state_updated_at = NOW() \
         WHERE sandbox_id = $1",
    )
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap();
}

/// Regression: a pod failure closed the turn its replacement was to resume, so
/// the resumed agent read its cut-off tool call as the user interrupting it.
#[sqlx::test]
async fn a_pod_death_under_a_running_intent_leaves_the_run_to_its_replacement(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    set_sandbox_running(&pool, "task-child").await;
    let (state, waker) = state_with_recording_waker(&pool);

    for lifecycle_event in ["pod_failed", "pod_evicted", "fatal"] {
        let event = sandbox_error_event(lifecycle_event, "task-child", lifecycle_event);
        handle_sandbox_fatal(&(&state).into(), &event).await;
    }

    assert!(visible_parent_texts(&pool, "task-parent").await.is_empty());
    assert!(waker.woken.lock().unwrap().is_empty());
}

#[sqlx::test]
async fn an_auto_stop_under_a_running_intent_still_closes_the_run(pool: PgPool) {
    seed_with_status(&pool, "task-a", TaskStatus::Error).await;
    set_sandbox_running(&pool, "task-a").await;
    let state = test_app_state(pool.clone());

    let event = sandbox_error_event("evt-a", "task-a", "auto_stopped");
    handle_sandbox_fatal(&(&state).into(), &event).await;

    assert_eq!(status_of(&pool, "task-a").await, TaskStatus::Open);
}

/// Records the task ids it is woken with.
#[derive(Default)]
struct RecordingWaker {
    woken: Mutex<Vec<String>>,
}

#[async_trait]
impl SandboxWaker for RecordingWaker {
    async fn wake(&self, task_id: &str) -> Result<(), String> {
        self.woken.lock().unwrap().push(task_id.to_string());
        Ok(())
    }
}

fn state_with_recording_waker(pool: &PgPool) -> (AppState, Arc<RecordingWaker>) {
    let waker = Arc::new(RecordingWaker::default());
    let mut state = test_app_state(pool.clone());
    state.sandbox_waker = waker.clone();
    (state, waker)
}

fn completed_event(event_id: &str, task_id: &str, turn_number: i32) -> AgentEvent {
    let mut event = terminal_event(
        event_id,
        task_id,
        "completed",
        serde_json::json!({ "is_error": false }),
    );
    event.turn_number = Some(turn_number);
    event
}

fn completion_notice(turn_number: i32) -> String {
    format!(
        "Child task `task-child` (Test task task-child) completed turn {turn_number}. \
         This notice is automatic and carries no result; read the child's conversation \
         if you need one. It needs no reply."
    )
}

/// A child that owes a result is not a silent success: its parent reads where
/// the value is, or that there is none and why.
#[sqlx::test]
async fn a_childs_notice_says_whether_it_submitted_the_result_it_was_asked_for(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    let (state, _waker) = state_with_recording_waker(&pool);
    for turn in [1, 2] {
        seed_turn_triggered_by(&pool, "task-child", turn, "task-parent").await;
        sqlx::query(
            "UPDATE task_turns SET output_schema = '{\"required\": [\"verdict\"]}', status = 'active'
              WHERE task_id = 'task-child' AND turn_number = $1",
        )
        .bind(turn)
        .execute(&pool)
        .await
        .unwrap();
        #[expect(clippy::disallowed_methods, reason = "the test acts for the child")]
        let child = moatless_types::access_control::ScopeContext::system();
        let value = if turn == 1 {
            serde_json::json!({})
        } else {
            serde_json::json!({ "verdict": "pass" })
        };
        let submitted = state
            .turn_outputs
            .submit(&child, "task-child", &value)
            .await;
        assert_eq!(submitted.is_ok(), turn == 2, "{submitted:?}");
        sqlx::query("UPDATE task_turns SET status = 'completed' WHERE turn_number = $1")
            .bind(turn)
            .execute(&pool)
            .await
            .unwrap();
        handle_agent_completed(
            &state,
            &completed_event(&format!("evt-{turn}"), "task-child", turn),
        )
        .await;
    }

    let notices = visible_parent_texts(&pool, "task-parent").await;
    assert!(
        notices[0].contains("has not submitted the result") && notices[0].contains("verdict"),
        "{}",
        notices[0]
    );
    assert!(
        notices[1].contains("turn 2 submitted one")
            && notices[1].contains("`moat tasks status task-child --result --json`"),
        "{}",
        notices[1]
    );
}

/// A Loop turn that ends without its result counts as a failure until a later
/// turn submits it: an ordinary turn in between must not clear the streak.
#[sqlx::test]
async fn a_loop_turn_without_its_result_holds_a_failure_streak(pool: PgPool) {
    seed_with_status(&pool, "t-loop", TaskStatus::Open).await;
    for statement in [
        "INSERT INTO loops (id, name, kind, scope, created_by) \
         VALUES ('loop-1', 'Checks', 'manual', 'global', 'loop-user')",
        "UPDATE tasks SET loop_id = 'loop-1' WHERE task_id = 't-loop'",
        "INSERT INTO task_turns (task_id, turn_number, status, output_schema) \
         VALUES ('t-loop', 1, 'completed', '{\"required\": [\"verdict\"]}'), \
                ('t-loop', 2, 'completed', NULL)",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let state = test_app_state(pool.clone());
    let complete = async |turn: i32| {
        turn_completed(
            &state.loop_failures,
            &state.turn_outputs,
            "t-loop",
            Some(turn),
        )
        .await;
        state.loop_failures.open_streaks(10).await.unwrap()
    };

    let missing = complete(1).await;
    assert_eq!(missing[0].failures, 1);
    assert!(
        missing[0].last_error.contains("without the result"),
        "{}",
        missing[0].last_error
    );
    assert_eq!(complete(2).await[0].failures, 1);

    #[expect(clippy::disallowed_methods, reason = "the test acts for the task")]
    let task = moatless_types::access_control::ScopeContext::system();
    state
        .turn_outputs
        .submit(&task, "t-loop", &serde_json::json!({ "verdict": "pass" }))
        .await
        .unwrap();
    assert_eq!(complete(2).await, []);
}

#[sqlx::test]
async fn completed_child_sends_parent_one_notice_and_one_wake(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    let mut assistant = make_message_row("task-child", "child-assistant-1");
    assistant.message_type = MessageType::Assistant;
    assistant.message_role = MessageRole::Assistant;
    assistant.message_text = Some("full child result that should stay out of parent".to_string());
    message_fixtures::seed_message(&pool, &assistant, &[], &ConversationWrite::default())
        .await
        .unwrap();
    let (state, waker) = state_with_recording_waker(&pool);

    handle_agent_completed(
        &state,
        &completed_event("evt-child-completed", "task-child", 1),
    )
    .await;

    assert_eq!(
        visible_parent_texts(&pool, "task-parent").await,
        vec![completion_notice(1)]
    );
    assert_eq!(
        *waker.woken.lock().unwrap(),
        vec!["task-parent".to_string()]
    );
    assert!(
        visible_parent_texts(&pool, "task-child").await.is_empty(),
        "the notice sets nothing off in the child"
    );
}

#[sqlx::test]
async fn redelivered_completion_adds_no_second_notice_but_a_new_turn_does(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    seed_turn_triggered_by(&pool, "task-child", 2, "task-parent").await;
    let (state, waker) = state_with_recording_waker(&pool);

    let first = completed_event("evt-turn-1", "task-child", 1);
    handle_agent_completed(&state, &first).await;
    // A rename between deliveries changes the notice text, not its identity.
    moatless_tasks::task::test_support::patch_task(
        &pool,
        "task-child",
        &TaskPatch {
            name: Some("Renamed child".to_string()),
            ..Default::default()
        },
        &user_scope("user-1"),
    )
    .await
    .unwrap();
    handle_agent_completed(&state, &first).await;
    handle_agent_completed(&state, &completed_event("evt-turn-2", "task-child", 2)).await;

    assert_eq!(
        visible_parent_texts(&pool, "task-parent").await,
        vec![
            completion_notice(1),
            completion_notice(2).replace("Test task task-child", "Renamed child"),
        ]
    );
    assert_eq!(
        *waker.woken.lock().unwrap(),
        vec!["task-parent".to_string(), "task-parent".to_string()],
        "the redelivery wakes nobody"
    );
    let queued = message_fixtures::pending_user_messages(&pool, "task-parent")
        .await
        .unwrap();
    let senders: Vec<Option<&str>> = queued.iter().map(|m| m.source_task_id.as_deref()).collect();
    assert_eq!(
        senders,
        [Some("task-child"), Some("task-child")],
        "one inbox item per turn, each from the child"
    );
}

#[sqlx::test]
async fn a_turn_leaving_background_commands_defers_the_notice_to_the_wake_turn(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    seed_turn_triggered_by(&pool, "task-child", 2, "task-parent").await;
    let (state, waker) = state_with_recording_waker(&pool);

    let mut first = completed_event("evt-turn-1", "task-child", 1);
    first.payload = serde_json::json!({ "is_error": false, "backgroundCommands": 1 });
    handle_agent_completed(&state, &first).await;

    assert!(visible_parent_texts(&pool, "task-parent").await.is_empty());
    assert!(waker.woken.lock().unwrap().is_empty());

    handle_agent_completed(&state, &completed_event("evt-turn-2", "task-child", 2)).await;

    assert_eq!(
        visible_parent_texts(&pool, "task-parent").await,
        vec![completion_notice(2)]
    );
    assert_eq!(
        *waker.woken.lock().unwrap(),
        vec!["task-parent".to_string()]
    );
}

async fn desired_state_of(pool: &PgPool, sandbox_id: &str) -> String {
    sqlx::query_scalar("SELECT desired_state FROM sandboxes WHERE sandbox_id = $1")
        .bind(sandbox_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_turn_leaving_background_commands_keeps_a_stop_when_done_sandbox(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    sqlx::query("UPDATE sandboxes SET stop_when_done = true WHERE sandbox_id = 'task-child'")
        .execute(&pool)
        .await
        .unwrap();
    let before = desired_state_of(&pool, "task-child").await;
    let state = test_app_state(pool.clone());

    let mut first = completed_event("evt-turn-1", "task-child", 1);
    first.payload = serde_json::json!({ "is_error": false, "backgroundCommands": 1 });
    handle_agent_completed(&state, &first).await;
    assert_eq!(desired_state_of(&pool, "task-child").await, before);

    handle_agent_completed(&state, &completed_event("evt-turn-2", "task-child", 2)).await;
    assert_eq!(desired_state_of(&pool, "task-child").await, "stopped");
}

/// Nobody else is on `task-child`'s Sandbox, so its own settle releases it, and
/// the parent is still told what the turn said.
#[sqlx::test]
async fn a_turn_whose_agent_settled_the_task_releases_its_sandbox(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    let before = desired_state_of(&pool, "task-child").await;
    let state = test_app_state(pool.clone());
    let caller = SettleCaller {
        sandbox: Some("task-child"),
        task_id: None,
    };
    let asked = settle_as_agent(
        &state.tasks,
        state.sandbox.clone(),
        &user_scope("user-1"),
        caller,
        "task-child",
    )
    .await
    .unwrap();
    assert_eq!(asked.settles, SettleTiming::AtTurnEnd);
    assert_eq!(desired_state_of(&pool, "task-child").await, before);

    apply_ingress_event(
        &pool,
        &TurnStateEvent {
            event_id: "evt-settle".to_string(),
            task_id: "task-child".to_string(),
            event_type: "agent".to_string(),
            sub_type: "completed".to_string(),
            is_error: false,
            agent_profile: None,
            turn_number: 1,
            payload: serde_json::json!({ "is_error": false }),
            timestamp: "2026-04-30T00:00:00.000Z".to_string(),
            transition: TurnTransition::Terminal(TurnStatus::Completed),
        },
    )
    .await
    .unwrap();
    handle_agent_completed(&state, &completed_event("evt-settle", "task-child", 1)).await;

    assert_eq!(desired_state_of(&pool, "task-child").await, "stopped");
    assert_eq!(visible_parent_texts(&pool, "task-parent").await.len(), 1);
}

#[sqlx::test]
async fn completed_fork_notifies_nobody(pool: PgPool) {
    let repo = make_repository_row("repo-1", "user-1");
    compose::seed_repository(&pool, &repo).await.unwrap();
    for task_id in ["task-source", "task-fork"] {
        task_fixtures::seed_task(&pool, &make_task_row(task_id, "user-1"))
            .await
            .unwrap();
    }
    let relation = TaskRelation::new(
        "task-fork",
        "task-source",
        TaskRelationType::ForkedFrom,
        serde_json::json!({}),
    );
    moatless_tasks::task::test_support::seed_relation(&pool, &relation)
        .await
        .unwrap();
    let (state, waker) = state_with_recording_waker(&pool);

    handle_agent_completed(&state, &completed_event("evt-fork", "task-fork", 1)).await;

    assert!(visible_parent_texts(&pool, "task-source").await.is_empty());
    assert!(waker.woken.lock().unwrap().is_empty());
}

#[sqlx::test]
async fn completed_child_of_a_closed_parent_notifies_nobody(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    moatless_tasks::task::test_support::patch_task(
        &pool,
        "task-parent",
        &TaskPatch {
            status: Some(TaskStatus::Closed),
            ..Default::default()
        },
        &user_scope("user-1"),
    )
    .await
    .unwrap();
    let (state, waker) = state_with_recording_waker(&pool);

    handle_agent_completed(&state, &completed_event("evt-closed", "task-child", 1)).await;

    assert!(visible_parent_texts(&pool, "task-parent").await.is_empty());
    assert!(waker.woken.lock().unwrap().is_empty());
}

#[sqlx::test]
async fn stopped_child_notifies_nobody(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    let (state, waker) = state_with_recording_waker(&pool);

    let event = terminal_event("evt-stop", "task-child", "stopped", serde_json::json!({}));
    handle_agent_stopped(&state, &event).await;

    assert!(visible_parent_texts(&pool, "task-parent").await.is_empty());
    assert!(waker.woken.lock().unwrap().is_empty());
}

#[sqlx::test]
async fn a_turn_the_parent_did_not_trigger_notifies_nobody(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    sqlx::query("INSERT INTO task_turns (task_id, turn_number) VALUES ('task-child', 1)")
        .execute(&pool)
        .await
        .unwrap();
    seed_turn_triggered_by(&pool, "task-child", 2, "task-other").await;
    let (state, waker) = state_with_recording_waker(&pool);

    handle_agent_completed(&state, &completed_event("evt-person", "task-child", 1)).await;
    handle_agent_completed(&state, &completed_event("evt-other", "task-child", 2)).await;
    let mut errored = terminal_event(
        "evt-person-error",
        "task-child",
        "error",
        serde_json::json!({ "error": "sandbox exploded" }),
    );
    errored.turn_number = Some(1);
    handle_agent_error(&(&state).into(), &errored).await;

    assert!(visible_parent_texts(&pool, "task-parent").await.is_empty());
    assert!(waker.woken.lock().unwrap().is_empty());
}

const ERROR_NOTICE: &str = "Child task `task-child` errored.\n\nError: sandbox exploded";

#[sqlx::test]
async fn errored_child_sends_parent_only_the_error_notice(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    let (state, waker) = state_with_recording_waker(&pool);

    let event = terminal_event(
        "evt-child-error",
        "task-child",
        "error",
        serde_json::json!({ "error": "sandbox exploded" }),
    );
    handle_agent_error(&(&state).into(), &event).await;

    assert_eq!(
        visible_parent_texts(&pool, "task-parent").await,
        vec![ERROR_NOTICE.to_string()]
    );
    assert_eq!(
        *waker.woken.lock().unwrap(),
        vec!["task-parent".to_string()]
    );
}

/// One Sandbox failure publishes `pod_evicted` and then `fatal`, and both reach
/// `handle_agent_error`; the parent is told once per child turn.
#[sqlx::test]
async fn a_second_error_in_one_turn_sends_no_second_notice(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    let (state, waker) = state_with_recording_waker(&pool);

    for (event_id, error) in [("evt-evicted", "sandbox exploded"), ("evt-fatal", "again")] {
        let mut event = terminal_event(
            event_id,
            "task-child",
            "error",
            serde_json::json!({ "error": error }),
        );
        event.turn_number = Some(1);
        handle_agent_error(&(&state).into(), &event).await;
    }

    assert_eq!(
        visible_parent_texts(&pool, "task-parent").await,
        vec![ERROR_NOTICE.to_string()]
    );
    assert_eq!(
        *waker.woken.lock().unwrap(),
        vec!["task-parent".to_string()]
    );
}

#[sqlx::test]
async fn an_error_result_under_completed_sends_only_the_error_notice(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    seed_turn_triggered_by(&pool, "task-child", 1, "task-parent").await;
    let (state, waker) = state_with_recording_waker(&pool);

    let event = terminal_event(
        "evt-child-error-result",
        "task-child",
        "completed",
        serde_json::json!({ "is_error": true, "error": "sandbox exploded" }),
    );
    handle_agent_completed(&state, &event).await;

    assert_eq!(
        visible_parent_texts(&pool, "task-parent").await,
        vec![ERROR_NOTICE.to_string()]
    );
    assert_eq!(
        *waker.woken.lock().unwrap(),
        vec!["task-parent".to_string()]
    );
}

// =========================================================================
// Orphaned-turn reconcile regression
// =========================================================================

#[sqlx::test]
async fn reconcile_error_keeps_closed_and_says_nothing(pool: PgPool) {
    // Mirrors `reaper::close_orphaned_turn`: a synthetic agent.error on a
    // closed task must keep it closed, writing no conversation row — a run
    // outcome isn't a Message; the turn's own status unblocks the UI.
    seed_with_status(&pool, "task-r", TaskStatus::Closed).await;
    let state = test_app_state(pool.clone());

    let event = terminal_event(
        "reconcile-task-r-1",
        "task-r",
        "error",
        serde_json::json!({
            "error": "The agent stopped without reporting a result.",
            "reason": "reconciled_orphaned_turn",
        }),
    );
    handle_agent_error(&(&state).into(), &event).await;

    assert_eq!(status_of(&pool, "task-r").await, TaskStatus::Closed);

    let (rows, _, _) = moatless_tasks::message::test_support::messages_for(&pool, "task-r")
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "a reconciled orphaned turn is not something anybody said: {rows:?}"
    );
}

// =========================================================================
// A child whose Sandbox never got past init
// =========================================================================

/// Queue `text` in `task_id`'s inbox as `source_task_id` sent it.
async fn send_from_task(state: &AppState, source_task_id: &str, task_id: &str, text: &str) {
    state
        .message_send
        .send_message_flow(
            task_id,
            text,
            None,
            None,
            None,
            &[],
            &[],
            false,
            moatless_types::task::ExternalOrigin {
                source_task_id: Some(source_task_id),
                ..moatless_types::task::ExternalOrigin::none()
            },
            false,
            None,
            &[],
            None,
            moatless_tasks::inbox::Delivery::Steer,
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .expect("queued");
}

/// The `auto_stopped` error the pod watcher publishes when the container exits
/// 78 during init, before any run opened a turn.
fn permanent_init_failure_event(task_id: &str) -> AgentEvent {
    let value = serde_json::json!({
        "eventId": "evt-init-78",
        "type": "sandbox",
        "subType": "error",
        "taskId": task_id,
        "timestamp": "2026-10-15T00:00:00.000Z",
        "isError": true,
        "payload": {
            "message": "Sandbox stopped: permanent init failure.",
            "error": "Sandbox stopped: permanent init failure.\nError: `clone failed`",
            "lifecycleEvent": "auto_stopped",
            "exitCode": 78,
            "initiator": "crash_autostop",
        },
    });
    serde_json::from_value(value).unwrap()
}

const INIT_FAILURE_NOTICE: &str = "Child task `task-child` errored.\n\nError: Sandbox stopped: \
                                   permanent init failure.\nError: `clone failed`";

/// Regression: a delegated child whose clone failed exited 78 before its agent
/// ran, and its parent was never told.
#[sqlx::test]
async fn a_child_failing_init_before_its_first_turn_tells_its_parent(pool: PgPool) {
    seed_task_pair_with_created_by(&pool, "task-parent", "task-child").await;
    let (state, waker) = state_with_recording_waker(&pool);
    send_from_task(&state, "task-parent", "task-child", "Fix the bug").await;

    handle_sandbox_fatal(
        &(&state).into(),
        &permanent_init_failure_event("task-child"),
    )
    .await;

    assert_eq!(
        visible_parent_texts(&pool, "task-parent").await,
        vec![INIT_FAILURE_NOTICE.to_string()]
    );
    assert_eq!(
        *waker.woken.lock().unwrap(),
        vec!["task-parent".to_string()]
    );
}
