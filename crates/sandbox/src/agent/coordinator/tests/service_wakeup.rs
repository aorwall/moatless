//! A scheduled wakeup arms from a turn and fires after it.

use super::fixtures::*;
use super::service_fixtures::*;
use super::*;
use crate::agent::handle::StopOutcome;

type Injected = Arc<Mutex<Vec<String>>>;

/// A service whose first turn asks to be woken after `delay_seconds`, and the
/// prompts its scheduled jobs inject.
fn service_that_schedules_a_wakeup(
    delay_seconds: u64,
    cancel: &CancellationToken,
) -> (mpsc::Sender<AgentCommand>, Injected) {
    let mut config = minimal_config();
    config.agent_profile = Some("claude-code".to_string());
    let injected = Injected::default();
    let registry = Arc::new(ScheduledJobRegistry::new(Arc::new(CapturingInjector {
        injected: Arc::clone(&injected),
    })));
    let script = Script::new(vec![
        Step::SessionReady(SessionId("sess-1".to_string())),
        Step::AcceptInput,
        Step::Block(block(serde_json::json!({
            "type": "tool_use",
            "id": "toolu_wake",
            "name": "ScheduleWakeup",
            "input": {
                "delaySeconds": delay_seconds,
                "prompt": "resume the task",
                "reason": "follow up"
            }
        }))),
        Step::Completed,
    ]);

    // Build the service directly so it uses the capturing registry.
    let (events, _received, _outbox_cancel) = recording_publisher_with_cancel(cancel.clone());
    let coordinator = Coordinator::new(HarnessRuntime::scripted(script), events, "task-1");
    let service = CoordinatorService::new(
        coordinator,
        Arc::new(AgentState::new()),
        Arc::new(config),
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(RecordingBackend {
            received: Arc::new(Mutex::new(Vec::new())),
        }),
        Arc::new(RwLock::new(None)),
        registry,
        Arc::new(crate::commands::CommandRegistry::for_test()),
        CredentialFailureDetector::default(),
        Arc::new(Dispatcher::new()),
        crate::workspace_sync::WorkspaceSyncTracker::new(),
    );
    let (tx, rx) = mpsc::channel::<AgentCommand>(64);
    tokio::spawn(service.run(rx, Heartbeat::new()));
    (tx, injected)
}

/// A `ScheduleWakeup` `tool_use` in a completed Turn's Source blocks arms a
/// wakeup job on the `AGENT_PROFILE` path; once its (zero) delay elapses the job
/// injects the scheduled prompt back into the service.
#[tokio::test]
async fn coordinator_service_arms_and_fires_scheduled_wakeup() {
    let cancel = CancellationToken::new();
    let (tx, injected) = service_that_schedules_a_wakeup(0, &cancel);

    let (ack_tx, _ack_rx) = oneshot::channel();
    tx.try_send(AgentCommand::Send {
        request: TurnRequest::text("go"),
        ack: ack_tx,
    })
    .expect("channel open");

    // The zero-delay wakeup arms at turn end and fires, injecting its prompt.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if injected
            .lock()
            .expect("lock")
            .iter()
            .any(|t| t == "resume the task")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "wakeup prompt was not injected within 5 s; got {:?}",
            injected.lock().expect("lock")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    cancel.cancel();
}

/// The turn ended just before its Stop arrived, so the wakeup it armed is all
/// that is left of it.
#[tokio::test(start_paused = true)]
async fn a_stop_for_the_last_run_cancels_the_wakeup_it_armed() {
    for stop in [false, true] {
        let cancel = CancellationToken::new();
        let (tx, injected) = service_that_schedules_a_wakeup(60, &cancel);
        let (ack, accepted) = oneshot::channel();
        tx.try_send(AgentCommand::Send {
            request: TurnRequest::text("go"),
            ack,
        })
        .expect("channel open");
        let run_id = accepted.await.expect("accepted").run_id;
        tokio::time::sleep(Duration::from_secs(1)).await;

        if stop {
            let (ack, stopped) = oneshot::channel();
            tx.try_send(AgentCommand::Stop {
                source: StopSource::User,
                run_id: Some(run_id),
                ack: Some(ack),
            })
            .expect("channel open");
            assert_eq!(stopped.await, Ok(StopOutcome::Superseded));
        }
        tokio::time::sleep(Duration::from_mins(5)).await;

        assert_eq!(injected.lock().expect("lock").is_empty(), stop);
        cancel.cancel();
    }
}
