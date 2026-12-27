//! A person's Stop and Force stop of an agent, against scripted stores.

use std::sync::{Arc, Mutex};

use moatless_core::events::test_support::{RecordedEvent, RecordingPublisher};
use moatless_ports::sandbox::{AgentStopOutcome, SandboxLifecycle, SandboxOpError};
use moatless_types::agent::AgentSubType;
use moatless_types::sandbox::{ArchiveRetention, SandboxDesiredState, SandboxStopReason};

use super::*;
use crate::task::dao::MockTaskDao;
use crate::task::test_support::make_task_row;
use crate::task_turn::dao::MockTaskTurnDao;

const OWNER: &str = "11111111-1111-1111-1111-111111111111";

/// Answers `stop_agent` with `outcome` and records which calls reached it.
struct FakeSandbox {
    outcome: AgentStopOutcome,
    calls: Mutex<Vec<&'static str>>,
    /// The run each `stop_agent` was limited to.
    runs: Mutex<Vec<Option<String>>>,
}

impl FakeSandbox {
    fn answering(outcome: AgentStopOutcome) -> Self {
        Self {
            outcome,
            calls: Mutex::new(Vec::new()),
            runs: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl SandboxLifecycle for FakeSandbox {
    async fn start(&self, _task_id: &str) -> Result<(), SandboxOpError> {
        unreachable!("no stop starts a sandbox")
    }
    async fn stop(&self, _task_id: &str, _reason: SandboxStopReason) -> Result<(), SandboxOpError> {
        self.calls.lock().unwrap().push("stop");
        Ok(())
    }
    async fn stop_agent(
        &self,
        _task_id: &str,
        _reason: SandboxStopReason,
        run_id: Option<&str>,
    ) -> AgentStopOutcome {
        self.calls.lock().unwrap().push("stop_agent");
        self.runs.lock().unwrap().push(run_id.map(str::to_string));
        self.outcome
    }
    async fn remove(
        &self,
        _task_id: &str,
        _retention: ArchiveRetention,
    ) -> Result<(), SandboxOpError> {
        unreachable!("no stop removes a sandbox")
    }
    async fn archive_storage(&self, _task_id: &str) -> Result<(), SandboxOpError> {
        unreachable!("no stop archives storage")
    }
    async fn stopped_with_storage(
        &self,
        _task_ids: &[String],
    ) -> Result<std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>, SandboxOpError>
    {
        unreachable!("no stop lists stopped sandboxes")
    }
    async fn desired_state(&self, _task_id: &str) -> Result<SandboxDesiredState, SandboxOpError> {
        unreachable!("no stop reads desired state")
    }
}

/// A store holding one writable `task-1`, whose sandbox also holds `members`.
fn tasks(members: &'static [&'static str]) -> TaskCommands {
    let mut store = MockTaskDao::new();
    store
        .expect_find_by_id()
        .returning(|task_id, _| Ok(Some(make_task_row(task_id, OWNER))));
    store.expect_list_sandbox_members().returning(|sandboxes| {
        assert_eq!(sandboxes, ["task-1".to_string()]);
        Ok(members
            .iter()
            .map(|member| (member.to_string(), "task-1".to_string()))
            .collect())
    });
    TaskCommands::new(Arc::new(store))
}

/// A turn store whose newest Turn is `latest`, each Turn on run `run-{n}`.
fn turns_at(latest: i32) -> MockTaskTurnDao {
    let mut turns = MockTaskTurnDao::new();
    turns
        .expect_latest_turn_number()
        .returning(move |_| Ok(Some(latest)));
    turns
        .expect_run_of_turn()
        .returning(|_, turn| Ok(Some(format!("run-{turn}"))));
    turns.expect_hold_restarted_messages().returning(|_| Ok(()));
    turns
}

fn owner() -> ScopeContext {
    ScopeContext::user(OWNER.to_string())
}

fn stops(events: &RecordingPublisher) -> usize {
    events
        .events()
        .iter()
        .filter(|event| **event == RecordedEvent::Agent(AgentSubType::Stopped))
        .count()
}

#[tokio::test]
async fn a_confirmed_stop_closes_the_turn_and_stamps_nothing() {
    let mut turns = turns_at(3);
    turns.expect_mark_stop_unresponsive().never();
    let turns = TaskTurns::new(Arc::new(turns));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Stopped);
    let events = RecordingPublisher::new();

    let outcome = stop_agent(
        &tasks(&[]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        None,
    )
    .await
    .unwrap();

    assert_eq!(outcome, AgentStopOutcome::Stopped);
    assert_eq!(stops(&events), 1);
}

/// The agent is still working, so its turn stays open: closing it would let a
/// send start a second agent beside the one that ignored the Stop.
#[tokio::test]
async fn an_unconfirmed_stop_stamps_the_turn_and_leaves_it_open() {
    let mut turns = turns_at(3);
    turns
        .expect_mark_stop_unresponsive()
        .withf(|task_id, _| task_id == "task-1")
        .times(1)
        .returning(|_, _| Ok(true));
    let turns = TaskTurns::new(Arc::new(turns));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Unresponsive);
    let events = RecordingPublisher::new();

    let outcome = stop_agent(
        &tasks(&[]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        None,
    )
    .await
    .unwrap();

    assert_eq!(outcome, AgentStopOutcome::Unresponsive);
    assert_eq!(stops(&events), 0);
}

#[tokio::test]
async fn a_force_stop_stops_the_sandbox_then_closes_the_turn() {
    let turns = TaskTurns::new(Arc::new(turns_at(3)));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Unresponsive);
    let events = RecordingPublisher::new();

    let outcome = force_stop_agent(
        &tasks(&["task-1"]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        Some(3),
    )
    .await
    .unwrap();

    assert_eq!(outcome, ForceStop::Released);
    assert_eq!(sandbox.calls(), ["stop"]);
    assert_eq!(stops(&events), 1);
}

#[tokio::test]
async fn a_force_stop_of_a_shared_sandbox_closes_only_this_turn() {
    let turns = TaskTurns::new(Arc::new(turns_at(3)));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Unresponsive);
    let events = RecordingPublisher::new();

    let outcome = force_stop_agent(
        &tasks(&["task-1", "fork-1"]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        None,
    )
    .await
    .unwrap();

    assert_eq!(outcome, ForceStop::Shared(vec!["fork-1".to_string()]));
    assert!(
        sandbox.calls().is_empty(),
        "the other member's sandbox stays up"
    );
    assert_eq!(stops(&events), 1);
}

#[tokio::test]
async fn a_force_stop_after_a_newer_turn_started_stops_nothing() {
    let turns = TaskTurns::new(Arc::new(turns_at(4)));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Stopped);
    let events = RecordingPublisher::new();

    let outcome = force_stop_agent(
        &tasks(&["task-1"]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        Some(3),
    )
    .await
    .unwrap();

    assert_eq!(outcome, ForceStop::Superseded);
    assert!(sandbox.calls().is_empty());
    assert_eq!(stops(&events), 0);
}

#[tokio::test]
async fn a_stop_of_an_unshared_sandbox_stops_the_sandbox() {
    let mut turns = turns_at(3);
    turns.expect_mark_stop_unresponsive().never();
    let turns = TaskTurns::new(Arc::new(turns));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Stopped);
    let events = RecordingPublisher::new();

    stop_task(
        &tasks(&["task-1"]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        None,
    )
    .await
    .unwrap();

    assert_eq!(sandbox.calls(), ["stop"]);
    assert_eq!(stops(&events), 1);
}

/// Settling a fork goes through `stop_task`; stopping the shared sandbox there
/// killed the other members' running turns.
#[tokio::test]
async fn a_stop_of_a_shared_sandbox_stops_only_this_agent() {
    let mut turns = turns_at(3);
    turns.expect_mark_stop_unresponsive().never();
    let turns = TaskTurns::new(Arc::new(turns));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Stopped);
    let events = RecordingPublisher::new();

    stop_task(
        &tasks(&["task-1", "fork-1"]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        None,
    )
    .await
    .unwrap();

    assert_eq!(sandbox.calls(), ["stop_agent"], "the sandbox stays up");
    assert_eq!(stops(&events), 1);
}

/// The stamp is what offers Force stop for an agent the sandbox stop no longer ends.
#[tokio::test]
async fn an_unconfirmed_stop_in_a_shared_sandbox_stamps_the_turn() {
    let mut turns = turns_at(3);
    turns
        .expect_mark_stop_unresponsive()
        .withf(|task_id, _| task_id == "task-1")
        .times(1)
        .returning(|_, _| Ok(true));
    let turns = TaskTurns::new(Arc::new(turns));
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Unresponsive);
    let events = RecordingPublisher::new();

    stop_task(
        &tasks(&["task-1", "fork-1"]),
        &turns,
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        None,
    )
    .await
    .unwrap();

    assert_eq!(sandbox.calls(), ["stop_agent"]);
    assert_eq!(stops(&events), 0);
}

/// A Task that stops another is recorded before the agent is stopped, whose
/// confirmation closes the turn. One that stops itself is nobody else's stop.
#[tokio::test]
async fn a_stop_by_another_task_is_recorded_on_the_turn() {
    for (stopped_by, recorded) in [(Some("parent"), 1), (Some("task-1"), 0), (None, 0)] {
        let mut turns = turns_at(3);
        turns
            .expect_mark_stopped_by()
            .withf(|task_id, by| task_id == "task-1" && by == "parent")
            .times(recorded)
            .returning(|_, _| Ok(true));
        let sandbox = FakeSandbox::answering(AgentStopOutcome::Stopped);
        stop_task(
            &tasks(&["task-1", "fork-1"]),
            &TaskTurns::new(Arc::new(turns)),
            &sandbox,
            None,
            &owner(),
            "task-1",
            stopped_by,
        )
        .await
        .unwrap();
        assert_eq!(sandbox.calls(), ["stop_agent"]);
    }
}

/// The queued Message's Turn started while the person's Stop was on its way.
/// Answered without the sandbox, because an older image cannot tell the two
/// Turns apart.
#[tokio::test]
async fn a_stop_for_a_turn_a_newer_one_followed_stops_nothing() {
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Stopped);
    let events = RecordingPublisher::new();

    let outcome = stop_agent(
        &tasks(&[]),
        &TaskTurns::new(Arc::new(turns_at(4))),
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        Some(3),
    )
    .await
    .unwrap();

    assert_eq!(outcome, AgentStopOutcome::Superseded);
    assert!(sandbox.calls().is_empty());
    assert_eq!(stops(&events), 0);
}

/// The newer Turn can start before the backend hears of it, so the sandbox is
/// told which run was meant and its refusal closes no Turn.
#[tokio::test]
async fn a_stop_the_sandbox_ignores_closes_no_turn() {
    let sandbox = FakeSandbox::answering(AgentStopOutcome::Superseded);
    let events = RecordingPublisher::new();

    let outcome = stop_agent(
        &tasks(&[]),
        &TaskTurns::new(Arc::new(turns_at(3))),
        &sandbox,
        Some(&events),
        &owner(),
        "task-1",
        Some(3),
    )
    .await
    .unwrap();

    assert_eq!(outcome, AgentStopOutcome::Superseded);
    assert_eq!(*sandbox.runs.lock().unwrap(), [Some("run-3".to_string())]);
    assert_eq!(stops(&events), 0);
}

/// A failed read must not leave the person unable to stop the agent, and a
/// stop that names no Turn still names the one it closes.
#[tokio::test]
async fn a_stop_without_a_known_run_stops_whatever_is_running() {
    let mut unreadable = MockTaskTurnDao::new();
    unreadable
        .expect_latest_turn_number()
        .returning(|_| Ok(Some(3)));
    unreadable
        .expect_run_of_turn()
        .returning(|_, _| Err(sqlx::Error::PoolTimedOut));
    unreadable
        .expect_hold_restarted_messages()
        .returning(|_| Ok(()));
    for (turns, asked) in [(turns_at(3), None), (unreadable, Some(3))] {
        let sandbox = FakeSandbox::answering(AgentStopOutcome::Stopped);
        let events = RecordingPublisher::new();

        let outcome = stop_agent(
            &tasks(&[]),
            &TaskTurns::new(Arc::new(turns)),
            &sandbox,
            Some(&events),
            &owner(),
            "task-1",
            asked,
        )
        .await
        .unwrap();

        assert_eq!(outcome, AgentStopOutcome::Stopped);
        assert_eq!(*sandbox.runs.lock().unwrap(), [None]);
        assert_eq!(events.agent_turns(), [Some(3)]);
    }
}
