//! A Stop or a retry acts on the turn it belongs to, whatever that turn is
//! doing when it arrives.

use super::fixtures::*;
use super::service_fixtures::*;
use super::*;
use crate::agent::coordinator::service::HarnessFactory;
use crate::agent::handle::{RunAck, StopOutcome};
use futures::FutureExt as _;

type Received = Arc<Mutex<Vec<PublishEventRequest>>>;
type Inputs = Arc<tokio::sync::Mutex<Vec<Input>>>;

/// Longer than every retry backoff put together.
const PAST_EVERY_RETRY: Duration = Duration::from_mins(10);

fn claude_config() -> Arc<Config> {
    let mut c = minimal_config();
    c.agent_profile = Some("claude-code".to_string());
    Arc::new(c)
}

/// A turn whose input is accepted and which then ends with `last`.
fn turn(last: Step) -> Script {
    Script::new(vec![
        Step::SessionReady(SessionId("s".to_string())),
        Step::AcceptInput,
        last,
    ])
}

fn failing() -> Script {
    turn(Step::Failed(process_exit_error()))
}

fn start(harness: HarnessRuntime) -> (mpsc::Sender<AgentCommand>, Received, GrpcEventPublisher) {
    service_with_harness(
        harness,
        claude_config(),
        Arc::new(AgentState::new()),
        CancellationToken::new(),
    )
}

fn service_over(coordinator: Coordinator) -> CoordinatorService {
    CoordinatorService::new(
        coordinator,
        Arc::new(AgentState::new()),
        claude_config(),
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(RecordingBackend {
            received: Arc::new(Mutex::new(Vec::new())),
        }),
        Arc::new(RwLock::new(None)),
        Arc::new(ScheduledJobRegistry::new(Arc::new(LateInjector::new()))),
        Arc::new(crate::commands::CommandRegistry::for_test()),
        CredentialFailureDetector::default(),
        Arc::new(Dispatcher::new()),
        crate::workspace_sync::WorkspaceSyncTracker::new(),
    )
}

fn send_on(
    tx: &mpsc::Sender<AgentCommand>,
    text: &str,
    agent_profile: Option<&str>,
) -> oneshot::Receiver<RunAck> {
    let (ack, rx) = oneshot::channel();
    tx.try_send(AgentCommand::Send {
        request: TurnRequest {
            agent_profile: agent_profile.map(str::to_string),
            ..TurnRequest::text(text)
        },
        ack,
    })
    .expect("channel open");
    rx
}

fn send(tx: &mpsc::Sender<AgentCommand>, text: &str) -> oneshot::Receiver<RunAck> {
    send_on(tx, text, None)
}

fn stop(tx: &mpsc::Sender<AgentCommand>) -> oneshot::Receiver<StopOutcome> {
    stop_run(tx, None)
}

fn stop_run(
    tx: &mpsc::Sender<AgentCommand>,
    run_id: Option<&str>,
) -> oneshot::Receiver<StopOutcome> {
    let (ack, rx) = oneshot::channel();
    tx.try_send(AgentCommand::Stop {
        source: StopSource::User,
        run_id: run_id.map(str::to_string),
        ack: Some(ack),
    })
    .expect("channel open");
    rx
}

/// `rx` resolved with a value before the paused clock ran a minute.
async fn settles<T>(rx: oneshot::Receiver<T>) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_mins(1), rx).await,
        Ok(Ok(_))
    )
}

async fn texts(inputs: &Inputs) -> Vec<String> {
    inputs.lock().await.iter().map(|i| i.text.clone()).collect()
}

/// The Run ids of the delivered events with the given sub-type.
fn runs(received: &Received, sub_type: &str) -> Vec<String> {
    received
        .lock()
        .expect("lock")
        .iter()
        .filter(|r| r.sub_type == sub_type)
        .map(|r| r.run_id.clone())
        .collect()
}

/// Let the turn that was just acknowledged fail and enter its backoff.
async fn enter_backoff(events: &GrpcEventPublisher, received: &Received) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    flush(events).await;
    assert_eq!(count_sub_type(received, "retrying"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_backoff_drops_the_retry() {
    let inputs = Inputs::default();
    let (tx, received, events) = start(HarnessRuntime::scripted_recording(
        failing(),
        Arc::clone(&inputs),
    ));
    send(&tx, "A").await.expect("accepted");
    enter_backoff(&events, &received).await;

    assert!(settles(stop(&tx)).await);
    tokio::time::sleep(PAST_EVERY_RETRY).await;
    flush(&events).await;

    assert_eq!(texts(&inputs).await, ["A"], "a stopped agent ran again");
    assert_eq!(runs(&received, "stopped"), runs(&received, "retrying"));
}

#[tokio::test(start_paused = true)]
async fn a_send_during_backoff_runs_after_the_retried_turn() {
    let inputs = Inputs::default();
    let (tx, received, events) = start(HarnessRuntime::scripted_sequence_recording(
        vec![failing(), turn(Step::Completed), turn(Step::Completed)],
        Arc::clone(&inputs),
    ));
    send(&tx, "A").await.expect("accepted");
    enter_backoff(&events, &received).await;

    assert!(settles(send(&tx, "B")).await);
    tokio::time::sleep(PAST_EVERY_RETRY).await;
    flush(&events).await;

    assert_eq!(texts(&inputs).await, ["A", "A", "B"]);
    let completed = runs(&received, "completed");
    assert_eq!(completed.len(), 2);
    assert_eq!(
        completed[..1],
        runs(&received, "retrying"),
        "the retry left its Run"
    );
    assert_ne!(completed[0], completed[1]);
}

/// A Send held for a retry that fails again is dropped unacknowledged, which
/// makes the dispatcher redeliver it.
#[tokio::test(start_paused = true)]
async fn a_send_held_for_a_retry_that_fails_is_handed_back() {
    let inputs = Inputs::default();
    let (tx, received, events) = start(HarnessRuntime::scripted_recording(
        failing(),
        Arc::clone(&inputs),
    ));
    send(&tx, "A").await.expect("accepted");
    enter_backoff(&events, &received).await;

    assert!(send(&tx, "B").await.is_err());
    tokio::time::sleep(PAST_EVERY_RETRY).await;
    assert!(texts(&inputs).await.iter().all(|text| text == "A"));
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_backoff_hands_back_the_sends_held_for_it() {
    let (tx, received, events) = start(HarnessRuntime::scripted(failing()));
    send(&tx, "A").await.expect("accepted");
    enter_backoff(&events, &received).await;

    let held = send(&tx, "B");
    assert!(settles(stop(&tx)).await);
    assert!(held.await.is_err());
}

/// The retry belongs to a harness the Task has left: its turn closes, and the
/// message runs on the new one.
#[tokio::test(start_paused = true)]
async fn a_send_on_another_profile_during_backoff_closes_the_waiting_turn() {
    let cancel = CancellationToken::new();
    let (events, received, _cancel) = recording_publisher_with_cancel(cancel);
    let inputs = Inputs::default();
    let recorded = Arc::clone(&inputs);
    let factory: HarnessFactory = Box::new(move |_, _| {
        Ok(HarnessRuntime::scripted_recording(
            turn(Step::Completed),
            Arc::clone(&recorded),
        ))
    });
    let harness = HarnessRuntime::scripted(failing());
    let service = service_over(Coordinator::new(harness, events.clone(), "task-1"))
        .with_harness_factory(factory);
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(service.run(rx, Heartbeat::new()));

    send(&tx, "A").await.expect("accepted");
    enter_backoff(&events, &received).await;
    let held = send(&tx, "held");
    assert!(settles(send_on(&tx, "B", Some("codex"))).await);
    assert!(
        held.now_or_never()
            .expect("neither run nor handed back")
            .is_err(),
        "a message held for the closed turn ran"
    );
    tokio::time::sleep(PAST_EVERY_RETRY).await;
    flush(&events).await;

    assert_eq!(texts(&inputs).await, ["B"]);
    assert_eq!(runs(&received, "error"), runs(&received, "retrying"));
    let error = only(&received, "error");
    let payload: serde_json::Value =
        serde_json::from_str(&error.payload_json).expect("payload is JSON");
    assert!(
        payload.get("reason").is_none(),
        "a reason would make the backend fall back to another profile"
    );
}

#[tokio::test(start_paused = true)]
async fn a_recovered_turn_retries_its_own_text() {
    let inputs = Inputs::default();
    let (tx, received, events) = start(HarnessRuntime::scripted_sequence_recording(
        vec![failing(), turn(Step::Completed)],
        Arc::clone(&inputs),
    ));
    tx.try_send(AgentCommand::Recover {
        request: TurnRequest {
            model: Some("m".to_string()),
            resume_session_id: Some("s".to_string()),
            ..TurnRequest::text("continue the work")
        },
        run_id: Some("run-0".to_string()),
    })
    .expect("channel open");
    tokio::time::sleep(PAST_EVERY_RETRY).await;
    flush(&events).await;

    let seen: Vec<_> = inputs
        .lock()
        .await
        .iter()
        .map(|i| (i.text.clone(), i.model.clone()))
        .collect();
    let expected = ("continue the work".to_string(), Some("m".to_string()));
    assert_eq!(seen, [expected.clone(), expected]);
    assert_eq!(runs(&received, "completed"), ["run-0"]);
}

#[tokio::test(start_paused = true)]
async fn a_stop_while_a_turn_opens_reaches_the_harness() {
    let (tx, received, events) = start(HarnessRuntime::scripted(Script::blocking_open()));
    let opening = send(&tx, "A");
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert!(settles(stop(&tx)).await);
    let opened = tokio::time::timeout(Duration::from_mins(1), opening)
        .await
        .expect("the open was never cancelled");
    assert!(opened.is_err(), "a cancelled open was accepted");
    flush(&events).await;
    assert_eq!(count_sub_type(&received, "stopped"), 1);
    assert_eq!(count_sub_type(&received, "error"), 0);
}

/// The harness has ended the turn by itself before the service reads any of its
/// signals, and the Stop is queued beside them. `select!` picks between the two
/// at random, so the repeats cover a Stop handled before, between and after them.
#[tokio::test(start_paused = true)]
async fn a_stop_racing_the_end_of_a_turn_settles_once() {
    for round in 0..100 {
        let end = if round % 2 == 0 {
            Step::Completed
        } else {
            Step::Failed(process_exit_error())
        };
        let (events, received, _cancel) = recording_publisher();
        let harness = HarnessRuntime::scripted_sequence(vec![turn(end), turn(Step::WaitForCancel)]);
        let mut coordinator = Coordinator::new(harness, events.clone(), "task-1");
        let (ack, _accepted) = oneshot::channel();
        coordinator
            .submit(Input::text("in-1", "A"), ack)
            .await
            .expect("submitted");
        tokio::time::sleep(Duration::from_millis(1)).await;
        let (tx, rx) = mpsc::channel(8);
        let stopped = stop(&tx);
        tokio::spawn(service_over(coordinator).run(rx, Heartbeat::new()));

        assert!(settles(stopped).await, "round {round}: never settled");
        flush(&events).await;
        assert_eq!(count_sub_type(&received, "stopped"), 1, "round {round}");
        assert_eq!(count_sub_type(&received, "error"), 0, "round {round}");

        // A Stop that never settled would swallow every later one.
        let _second = send(&tx, "B");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(settles(stop(&tx)).await, "round {round}: the next Stop");
        flush(&events).await;
        assert_eq!(count_sub_type(&received, "stopped"), 2, "round {round}");
    }
}

/// Pi and mini-SWE open a turn before they accept its input, so a turn can end
/// in between.
#[tokio::test(start_paused = true)]
async fn a_turn_stopped_before_it_accepts_its_input_settles() {
    let ready = Step::SessionReady(SessionId("s".to_string()));
    let (tx, received, events) = start(HarnessRuntime::scripted(Script::new(vec![
        ready,
        Step::WaitForCancel,
    ])));
    let accepted = send(&tx, "A");
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert!(settles(stop(&tx)).await);
    assert!(settles(accepted).await, "the message would be redelivered");
    flush(&events).await;
    assert_eq!(count_sub_type(&received, "stopped"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_fails_before_it_accepts_its_input_retries() {
    let inputs = Inputs::default();
    let ready = Step::SessionReady(SessionId("s".to_string()));
    let failed = Script::new(vec![ready, Step::Failed(process_exit_error())]);
    let (tx, received, events) = start(HarnessRuntime::scripted_sequence_recording(
        vec![failed, turn(Step::Completed)],
        Arc::clone(&inputs),
    ));

    assert!(settles(send(&tx, "A")).await);
    tokio::time::sleep(PAST_EVERY_RETRY).await;
    flush(&events).await;

    assert_eq!(texts(&inputs).await, ["A", "A"]);
    assert_eq!(runs(&received, "completed"), runs(&received, "retrying"));
}

/// Run "A" to its end, answering the id of its Run.
async fn finish_a_run(
    tx: &mpsc::Sender<AgentCommand>,
    received: &Received,
    events: &GrpcEventPublisher,
) -> String {
    let run_id = send(tx, "A").await.expect("accepted").run_id;
    tokio::time::sleep(Duration::from_secs(1)).await;
    flush(events).await;
    assert_eq!(runs(received, "completed"), [run_id.as_str()]);
    run_id
}

#[tokio::test(start_paused = true)]
async fn a_stop_for_a_finished_run_spares_the_next_one() {
    let (tx, received, events) = start(HarnessRuntime::scripted_sequence(vec![
        turn(Step::Completed),
        turn(Step::WaitForCancel),
    ]));
    let finished = finish_a_run(&tx, &received, &events).await;
    let next = send(&tx, "B").await.expect("accepted").run_id;

    let late = stop_run(&tx, Some(&finished)).await;
    assert_eq!(late, Ok(StopOutcome::Superseded));
    flush(&events).await;
    assert_eq!(count_sub_type(&received, "stopped"), 0);

    let named = stop_run(&tx, Some(&next)).await;
    assert_eq!(named, Ok(StopOutcome::Stopped));
    flush(&events).await;
    assert_eq!(runs(&received, "stopped"), [next]);
}

/// The coordinator still holds the finished Run's id here, so comparing ids
/// alone would cancel the opening.
#[tokio::test(start_paused = true)]
async fn a_stop_for_a_finished_run_spares_the_one_opening() {
    let (tx, received, events) = start(HarnessRuntime::scripted_sequence(vec![
        turn(Step::Completed),
        Script::blocking_open(),
    ]));
    let finished = finish_a_run(&tx, &received, &events).await;
    let opening = send(&tx, "B");
    tokio::time::sleep(Duration::from_secs(1)).await;

    let late = stop_run(&tx, Some(&finished)).await;
    assert_eq!(late, Ok(StopOutcome::Superseded));
    tokio::time::sleep(Duration::from_mins(1)).await;
    assert!(
        opening.now_or_never().is_none(),
        "the opening was cancelled"
    );
}

/// Marked stopped, the agent would hold the message queued behind its Run.
#[tokio::test(start_paused = true)]
async fn a_stop_for_a_finished_run_does_not_mark_an_idle_agent_stopped() {
    let agent_state = Arc::new(AgentState::new());
    let (tx, received, events) = service_with_harness(
        HarnessRuntime::scripted(turn(Step::Completed)),
        claude_config(),
        Arc::clone(&agent_state),
        CancellationToken::new(),
    );
    let finished = finish_a_run(&tx, &received, &events).await;

    let late = stop_run(&tx, Some(&finished)).await;
    assert_eq!(late, Ok(StopOutcome::Superseded));
    assert_eq!(
        agent_state.status().await,
        crate::agent::types::AgentStatus::Idle
    );
    flush(&events).await;
    assert_eq!(
        runs(&received, "stopped"),
        [finished],
        "a turn whose end was lost would stay open"
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_naming_a_run_in_backoff_drops_its_retry() {
    let inputs = Inputs::default();
    let (tx, received, events) = start(HarnessRuntime::scripted_recording(
        failing(),
        Arc::clone(&inputs),
    ));
    let run_id = send(&tx, "A").await.expect("accepted").run_id;
    enter_backoff(&events, &received).await;

    let stopped = stop_run(&tx, Some(&run_id)).await;
    assert_eq!(stopped, Ok(StopOutcome::Stopped));
    tokio::time::sleep(PAST_EVERY_RETRY).await;
    assert_eq!(texts(&inputs).await, ["A"], "a stopped agent ran again");
}
