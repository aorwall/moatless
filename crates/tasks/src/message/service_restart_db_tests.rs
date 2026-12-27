//! "Stop and send" against a real store: what a refusal, a replay and an ended
//! turn leave running.

use std::sync::{Arc, Mutex};

use moatless_core::events::test_support::RecordingPublisher;
use moatless_ports::sandbox::{AgentStopOutcome, SandboxOpError};
use moatless_types::sandbox::{ArchiveRetention, SandboxDesiredState, SandboxStopReason};
use sqlx::PgPool;

use super::*;
use crate::message::send::SelfEchoGuard;
use crate::task::test_support::seed_bare_task;
use crate::task_turn::models::{TurnStatus, TurnTransition};

const MESSAGE: &str = "00000000-0000-4000-8000-000000000001";

struct NoEcho;

impl SelfEchoGuard for NoEcho {
    fn sent_recently(&self, _task_id: &str, _ext_id: &str) -> bool {
        false
    }
    fn candidate_ids(&self, _adapter: Option<&str>, ext_id: &str) -> Vec<String> {
        vec![ext_id.to_string()]
    }
}

struct Awake;

#[async_trait::async_trait]
impl SandboxWaker for Awake {
    async fn wake(&self, _task_id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Records each stop's run, and how many Messages were stored when it came.
struct FakeSandbox {
    pool: PgPool,
    stops: Mutex<Vec<(Option<String>, i64)>>,
    outcome: AgentStopOutcome,
}

#[async_trait::async_trait]
impl SandboxLifecycle for FakeSandbox {
    async fn start(&self, _: &str) -> Result<(), SandboxOpError> {
        unreachable!("a restart starts no sandbox itself")
    }
    async fn stop(&self, _: &str, _: SandboxStopReason) -> Result<(), SandboxOpError> {
        unreachable!("a restart leaves the sandbox up")
    }
    async fn stop_agent(
        &self,
        task_id: &str,
        _: SandboxStopReason,
        run_id: Option<&str>,
    ) -> AgentStopOutcome {
        let stored = inbox_size(&self.pool, task_id).await;
        self.stops
            .lock()
            .unwrap()
            .push((run_id.map(str::to_string), stored));
        self.outcome
    }
    async fn remove(&self, _: &str, _: ArchiveRetention) -> Result<(), SandboxOpError> {
        unreachable!("a restart removes no sandbox")
    }
    async fn archive_storage(&self, _: &str) -> Result<(), SandboxOpError> {
        unreachable!("a restart archives nothing")
    }
    async fn stopped_with_storage(
        &self,
        _: &[String],
    ) -> Result<std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>, SandboxOpError>
    {
        unreachable!("a restart lists no sandboxes")
    }
    async fn desired_state(&self, _: &str) -> Result<SandboxDesiredState, SandboxOpError> {
        unreachable!("a restart reads no desired state")
    }
}

async fn inbox_size(pool: &PgPool, task_id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM task_inbox WHERE task_id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// One Task with Turn 1 running, on run `run-1`.
struct Fixture {
    pool: PgPool,
    sandbox: FakeSandbox,
    events: RecordingPublisher,
    turns: Arc<TaskTurns>,
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        seed_bare_task(&pool, "t1", "open").await;
        let turns = crate::compose::task_graph(pool.clone()).task_turns();
        turns.resolve_turn_for_run("t1", "run-1").await.unwrap();
        Self {
            sandbox: FakeSandbox {
                pool: pool.clone(),
                stops: Mutex::new(Vec::new()),
                outcome: AgentStopOutcome::Stopped,
            },
            pool,
            events: RecordingPublisher::new(),
            turns,
        }
    }

    async fn restart(
        &self,
        user_id: &str,
        turn_number: Option<i32>,
        spend_limit_usd: Option<f64>,
        message: UserMessage,
    ) -> Result<Option<String>, MessageError> {
        let send = MessageSendService::new(
            Arc::new(crate::message::dao::PgMessageDao(self.pool.clone())),
            Arc::new(crate::task::dao::store_over(&self.pool)),
            Arc::new(crate::task_turn::dao::PgTaskTurnDao(self.pool.clone())),
            moatless_core::file_storage::test_support::files_from(vec![]),
            Arc::new(NoEcho),
            crate::inbox::InboxService::new(self.pool.clone()),
            spend_limit_usd,
        );
        let scope = ScopeContext::user(user_id.to_string());
        restart_with_message(
            &crate::compose::task_graph(self.pool.clone()).tasks(),
            &send,
            &Awake,
            &Sender {
                user_id,
                scope: &scope,
                is_agent_context: false,
            },
            "t1",
            message,
            Restart {
                turns: &self.turns,
                sandbox: &self.sandbox,
                events: Some(&self.events),
                turn_number,
            },
        )
        .await
    }

    /// The person's plain Stop of `turn_number`, which the sandbox answers with
    /// `outcome`.
    async fn stop(&mut self, turn_number: i32, outcome: AgentStopOutcome) {
        self.sandbox.outcome = outcome;
        crate::task::stop::stop_agent(
            &crate::compose::task_graph(self.pool.clone()).tasks(),
            &self.turns,
            &self.sandbox,
            Some(&self.events),
            &ScopeContext::user("user-1".to_string()),
            "t1",
            Some(turn_number),
        )
        .await
        .unwrap();
    }

    /// Which Tasks the reaper and the reconciler wake once Turn 1 ends as
    /// stopped by a person.
    async fn woken_after_the_turn_stops(&self) -> (Vec<String>, Vec<String>) {
        self.turns
            .project_turn(
                "t1",
                1,
                None,
                TurnTransition::Terminal(TurnStatus::Stopped),
                chrono::Utc::now(),
            )
            .await
            .unwrap();
        let later = chrono::Utc::now() + chrono::Duration::minutes(1);
        let reaped = crate::inbox::dao::stranded(&self.pool, later)
            .await
            .unwrap()
            .into_iter()
            .map(|(task_id, _)| task_id)
            .collect();
        let reconciled = crate::inbox::dao::members_awaiting_dispatch(&self.pool, "t1")
            .await
            .unwrap();
        (reaped, reconciled)
    }

    fn stops(&self) -> Vec<(Option<String>, i64)> {
        self.sandbox.stops.lock().unwrap().clone()
    }
}

fn message() -> UserMessage {
    UserMessage {
        text: "do this instead".to_string(),
        message_uuid: Some(MESSAGE.to_string()),
        ..Default::default()
    }
}

/// Stored first, the Message could be delivered into the turn being stopped.
#[sqlx::test]
async fn a_restart_stops_the_named_turn_then_queues_the_message(pool: PgPool) {
    let fixture = Fixture::new(pool).await;

    let sent = fixture.restart("user-1", Some(1), None, message()).await;

    assert_eq!(sent.unwrap().as_deref(), Some(MESSAGE));
    assert_eq!(fixture.stops(), [(Some("run-1".to_string()), 0)]);
    assert_eq!(fixture.events.agent_turns(), [Some(1)]);
    let queued: bool = sqlx::query_scalar(
        "SELECT (delivery_options->>'queue')::bool FROM task_inbox WHERE task_id = 't1'",
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert!(queued);
}

/// The connection dropped before the answer, so the client sent it again
/// while the agent was already working on it.
#[sqlx::test]
async fn a_replayed_restart_does_nothing(pool: PgPool) {
    let fixture = Fixture::new(pool).await;
    fixture
        .restart("user-1", None, None, message())
        .await
        .unwrap();

    let replayed = fixture.restart("user-1", None, None, message()).await;

    assert_eq!(replayed.unwrap(), None);
    assert_eq!(fixture.stops().len(), 1);
    assert_eq!(inbox_size(&fixture.pool, "t1").await, 1);
}

#[sqlx::test]
async fn a_refused_restart_stops_nothing(pool: PgPool) {
    let fixture = Fixture::new(pool).await;
    let missing_file = UserMessage {
        file_ids: vec!["no-such-file".to_string()],
        ..message()
    };
    let bad_id = UserMessage {
        message_uuid: Some("not-a-uuid".to_string()),
        ..message()
    };

    let refused = [
        fixture.restart("user-1", Some(1), None, missing_file).await,
        fixture.restart("user-1", Some(1), None, bad_id).await,
        fixture
            .restart("user-1", Some(1), Some(0.0), message())
            .await,
        fixture.restart("user-2", Some(1), None, message()).await,
    ];

    assert!(matches!(
        refused,
        [
            Err(MessageError::BadRequest(_)),
            Err(MessageError::BadRequest(_)),
            Err(MessageError::SpendLimit { .. }),
            Err(MessageError::NotFound(_)),
        ]
    ));
    assert_eq!(fixture.stops(), []);
    assert_eq!(inbox_size(&fixture.pool, "t1").await, 0);
}

/// The Message then waits for the newer Turn instead of ending it.
#[sqlx::test]
async fn a_restart_of_an_ended_turn_queues_behind_the_newer_one(pool: PgPool) {
    let fixture = Fixture::new(pool).await;
    fixture
        .turns
        .resolve_turn_for_run("t1", "run-2")
        .await
        .unwrap();

    let sent = fixture.restart("user-1", Some(1), None, message()).await;

    assert_eq!(sent.unwrap().as_deref(), Some(MESSAGE));
    assert_eq!(fixture.stops(), []);
}

/// The turn ends after the Message is stored, as a turn a person stopped with
/// work queued does, but this person asked for the Message to run.
#[sqlx::test]
async fn a_restart_whose_stop_is_not_confirmed_runs_once_the_turn_ends(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.sandbox.outcome = AgentStopOutcome::Unresponsive;
    fixture
        .restart("user-1", Some(1), None, message())
        .await
        .unwrap();

    let (reaped, reconciled) = fixture.woken_after_the_turn_stops().await;

    assert_eq!(reaped, ["t1"]);
    assert_eq!(reconciled, ["t1"]);
}

/// Its own stop did nothing, so the Message is one more in the queue the
/// person's next Stop holds.
#[sqlx::test]
async fn a_restart_whose_stop_was_ignored_is_held_by_a_later_stop(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.sandbox.outcome = AgentStopOutcome::Superseded;
    fixture
        .restart("user-1", Some(1), None, message())
        .await
        .unwrap();

    let (reaped, reconciled) = fixture.woken_after_the_turn_stops().await;

    assert!(reaped.is_empty(), "the reaper wakes {reaped:?}");
    assert!(reconciled.is_empty(), "the reconciler wakes {reconciled:?}");
}

#[sqlx::test]
async fn a_restarts_message_is_held_by_a_stop_pressed_after_it(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.sandbox.outcome = AgentStopOutcome::Unresponsive;
    fixture
        .restart("user-1", Some(1), None, message())
        .await
        .unwrap();

    fixture.stop(1, AgentStopOutcome::Stopped).await;

    let (reaped, reconciled) = fixture.woken_after_the_turn_stops().await;
    assert!(reaped.is_empty(), "the reaper wakes {reaped:?}");
    assert!(reconciled.is_empty(), "the reconciler wakes {reconciled:?}");
}

#[sqlx::test]
async fn an_ignored_stop_does_not_hold_a_restarts_message(pool: PgPool) {
    let mut fixture = Fixture::new(pool).await;
    fixture.sandbox.outcome = AgentStopOutcome::Unresponsive;
    fixture
        .restart("user-1", Some(1), None, message())
        .await
        .unwrap();

    fixture.stop(1, AgentStopOutcome::Superseded).await;

    let (reaped, reconciled) = fixture.woken_after_the_turn_stops().await;
    assert_eq!(reaped, ["t1"]);
    assert_eq!(reconciled, ["t1"]);
}
