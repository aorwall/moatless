//! PostgreSQL tests for the task event store. Covers the stop fan-out dedupe
//! query that `handle_agent_stopped` guards on.

use sqlx::PgPool;

use crate::task::test_support::make_task_row;
use crate::task_event::dao::{PgTaskEventDao, TaskEventDao};
use crate::task_event::models::InsertTaskEvent;
use moatless_workspaces::test_support::make_repository_row;

async fn seed_task(pool: &PgPool, task_id: &str) {
    let repo = make_repository_row("repo-1", "user-1");
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .expect("seed repo");
    let task = make_task_row(task_id, "user-1");
    crate::task::test_support::seed_task(pool, &task)
        .await
        .expect("seed task");
}

/// Append an `agent` event, in call order — `id` is a bigserial, so call order
/// is log order, which is exactly what the dedupe compares on.
async fn log_agent_event(repo: &PgTaskEventDao, task_id: &str, event_id: &str, sub: &str) {
    log_turn_event(repo, task_id, event_id, sub, Some(1)).await;
}

async fn log_turn_event(
    repo: &PgTaskEventDao,
    task_id: &str,
    event_id: &str,
    sub: &str,
    turn_number: Option<i32>,
) {
    repo.insert_event(&InsertTaskEvent {
        event_id: event_id.to_string(),
        task_id: task_id.to_string(),
        event_type: "agent".to_string(),
        sub_type: sub.to_string(),
        is_error: sub == "error",
        agent_profile: Some("claude-code".to_string()),
        turn_number,
        payload: serde_json::json!({}),
        timestamp: "2026-07-12T00:00:00.000Z".to_string(),
    })
    .await
    .expect("log event");
}

#[sqlx::test]
async fn exactly_one_of_a_double_stop_fan_out_survives(pool: PgPool) {
    seed_task(&pool, "task-a").await;
    let repo = PgTaskEventDao(pool.clone());

    // One user stop, two publishers: the sandbox answering `StopAgent` and the
    // /stop handler. Both rows are in the log before either is dispatched.
    log_agent_event(&repo, "task-a", "started-1", "started").await;
    log_agent_event(&repo, "task-a", "stopped-sandbox", "stopped").await;
    log_agent_event(&repo, "task-a", "stopped-http", "stopped").await;

    assert!(
        !repo
            .agent_run_already_terminal("task-a", "stopped-sandbox")
            .await
            .unwrap(),
        "the first stop logged does the work"
    );
    assert!(
        repo.agent_run_already_terminal("task-a", "stopped-http")
            .await
            .unwrap(),
        "the second stop logged is a duplicate"
    );
}

#[sqlx::test]
async fn a_new_run_reopens_the_guard(pool: PgPool) {
    seed_task(&pool, "task-a").await;
    let repo = PgTaskEventDao(pool.clone());

    log_agent_event(&repo, "task-a", "started-1", "started").await;
    log_agent_event(&repo, "task-a", "stopped-1", "stopped").await;
    // Next turn: the `started` between the two stops is what keeps the second
    // turn's stop from reading as a duplicate of the first turn's.
    log_agent_event(&repo, "task-a", "started-2", "started").await;
    log_agent_event(&repo, "task-a", "stopped-2", "stopped").await;

    let duplicate = repo
        .agent_run_already_terminal("task-a", "stopped-2")
        .await
        .unwrap();
    assert!(!duplicate);
}

#[sqlx::test]
async fn a_stop_after_the_run_completed_is_dropped(pool: PgPool) {
    seed_task(&pool, "task-a").await;
    let repo = PgTaskEventDao(pool.clone());

    log_agent_event(&repo, "task-a", "started-1", "started").await;
    log_agent_event(&repo, "task-a", "completed-1", "completed").await;
    log_agent_event(&repo, "task-a", "stopped-late", "stopped").await;

    assert!(
        repo.agent_run_already_terminal("task-a", "stopped-late")
            .await
            .unwrap(),
        "a stop racing the agent's own completion has nothing to add"
    );
}

/// A Stop pressed as a turn ends is logged after the queued message's turn
/// started, and must not be handled as a stop of that one.
#[sqlx::test]
async fn a_late_stop_of_an_ended_turn_is_dropped_though_the_next_one_started(pool: PgPool) {
    seed_task(&pool, "task-a").await;
    let repo = PgTaskEventDao(pool.clone());

    log_turn_event(&repo, "task-a", "started-1", "started", Some(1)).await;
    log_turn_event(&repo, "task-a", "completed-1", "completed", Some(1)).await;
    log_turn_event(&repo, "task-a", "started-2", "started", Some(2)).await;
    log_turn_event(&repo, "task-a", "stopped-1", "stopped", Some(1)).await;
    log_turn_event(&repo, "task-a", "stopped-any", "stopped", None).await;

    let terminal = |event| repo.agent_run_already_terminal("task-a", event);
    assert!(terminal("stopped-1").await.unwrap());
    assert!(
        terminal("stopped-any").await.unwrap(),
        "without a turn, the newest run-state event decides"
    );
}

#[sqlx::test]
async fn an_unlogged_event_fails_open(pool: PgPool) {
    seed_task(&pool, "task-a").await;
    let repo = PgTaskEventDao(pool.clone());

    log_agent_event(&repo, "task-a", "started-1", "started").await;
    log_agent_event(&repo, "task-a", "stopped-1", "stopped").await;

    // Event persistence is best-effort; a stop whose row never landed must
    // still be handled rather than silently swallowed.
    let duplicate = repo
        .agent_run_already_terminal("task-a", "never-persisted")
        .await
        .unwrap();
    assert!(!duplicate);
}

#[sqlx::test]
async fn other_tasks_and_non_run_state_events_are_ignored(pool: PgPool) {
    seed_task(&pool, "task-a").await;
    seed_task_only(&pool, "task-b").await;
    let repo = PgTaskEventDao(pool.clone());

    log_agent_event(&repo, "task-b", "stopped-b", "stopped").await;
    log_agent_event(&repo, "task-a", "started-1", "started").await;
    // `message` / `session_init` are not run-state markers.
    log_agent_event(&repo, "task-a", "message-1", "message").await;
    log_agent_event(&repo, "task-a", "stopped-1", "stopped").await;

    let duplicate = repo
        .agent_run_already_terminal("task-a", "stopped-1")
        .await
        .unwrap();
    assert!(!duplicate);
}

/// `seed_task` inserts the shared repository row; a second task reuses it.
async fn seed_task_only(pool: &PgPool, task_id: &str) {
    let task = make_task_row(task_id, "user-1");
    crate::task::test_support::seed_task(pool, &task)
        .await
        .expect("seed task");
}
