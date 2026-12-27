//! A message sent into a running turn counts as delivered once Claude has read
//! it, and is answered exactly once.
//!
//! Drives the real service and `ClaudeProcess` over `fake_claude.py`. An unacked
//! message stays pending in the backend, whose redelivery is a second [`send`].

use super::fixtures::*;
use super::service_fixtures::*;
use super::*;
use crate::agent::handle::RunAck;
use crate::agent::harness::ClaudeConfig;
use crate::agent::prompt::PromptResponse;

const WAIT: Duration = Duration::from_secs(20);

struct Steering {
    dir: tempfile::TempDir,
    tx: mpsc::Sender<AgentCommand>,
    received: Arc<Mutex<Vec<PublishEventRequest>>>,
    events: GrpcEventPublisher,
    agent_state: Arc<AgentState>,
    _cancel: tokio_util::sync::DropGuard,
}

impl Steering {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = |name: &str| dir.path().join(name).display().to_string();
        for sub in ["workspace", "claude"] {
            std::fs::create_dir(dir.path().join(sub)).expect("create dir");
        }
        std::fs::write(path("cli"), include_str!("fake_claude.py")).expect("write CLI");
        std::fs::set_permissions(path("cli"), std::fs::Permissions::from_mode(0o755))
            .expect("make the CLI executable");

        let mut config = minimal_config();
        config.agent_profile = Some("claude-code".to_string());
        config.workspace_dir = path("workspace");
        config.repo_dir = path("workspace");
        config.claude_config_dir = path("claude");
        config.claude_cli_path = path("cli");
        let config = Arc::new(config);
        let agent_state = Arc::new(AgentState::new());
        let harness = HarnessRuntime::claude(ClaudeConfig {
            config: Arc::clone(&config),
            agent_state: Arc::clone(&agent_state),
            agent_profile: Some("claude-code".to_string()),
            events: None,
            trajectory: None,
        });
        let cancel = CancellationToken::new();
        let (tx, received, events) =
            service_with_harness(harness, config, Arc::clone(&agent_state), cancel.clone());
        Self {
            dir,
            tx,
            received,
            events,
            agent_state,
            _cancel: cancel.drop_guard(),
        }
    }

    /// Send the Task's first message.
    async fn open(&self, text: &str) -> RunAck {
        delivered(self.submit(text, true)).await.expect("acked")
    }

    fn send(&self, text: &str) -> oneshot::Receiver<RunAck> {
        self.submit(text, false)
    }

    fn submit(&self, text: &str, start_fresh: bool) -> oneshot::Receiver<RunAck> {
        let (ack, rx) = oneshot::channel();
        self.tx
            .try_send(AgentCommand::Send {
                request: TurnRequest {
                    start_fresh,
                    ..TurnRequest::text(text)
                },
                ack,
            })
            .expect("channel open");
        rx
    }

    /// Wait until `count` events of `sub_type` were published.
    async fn published(&self, sub_type: &str, count: usize) {
        let reached = async {
            loop {
                flush(&self.events).await;
                if count_sub_type(&self.received, sub_type) >= count {
                    return;
                }
                // reason: each pass flushes the publisher and counts again; nothing
                // signals that an event was published.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        assert!(
            tokio::time::timeout(WAIT, reached).await.is_ok(),
            "no {count} × {sub_type} in {:?}",
            sub_types(&self.received)
        );
        assert_eq!(count_sub_type(&self.received, sub_type), count);
    }

    /// Wait until the CLI holds the message `text`.
    async fn held_by_the_cli(&self, text: &str) {
        let path = self.dir.path().join("claude/received");
        let reached = async {
            while !std::fs::read_to_string(&path)
                .unwrap_or_default()
                .lines()
                .any(|line| line == text)
            {
                // reason: polls a file the fake CLI process writes, which raises no
                // event here.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(WAIT, reached)
            .await
            .expect("the CLI never got the message");
    }

    /// What the turn cost: the fake CLI charges 0.5 per result.
    fn cost(&self) -> f64 {
        let completed: serde_json::Value =
            serde_json::from_str(&only(&self.received, "completed").payload_json).expect("payload");
        completed["total_cost_usd"].as_f64().expect("a cost")
    }

    /// How many sessions the CLI wrote a transcript for.
    fn sessions(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("claude/projects"))
            .expect("the projects dir")
            .flat_map(|project| std::fs::read_dir(project.expect("entry").path()).expect("dir"))
            .count()
    }

    /// The messages behind each model request, in order.
    fn requests(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.dir.path().join("claude/requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a logged request"))
            .collect()
    }
}

/// Whether the message was acknowledged; `None` for a dropped ack, which leaves
/// it pending for redelivery.
async fn delivered(ack: oneshot::Receiver<RunAck>) -> Option<RunAck> {
    tokio::time::timeout(WAIT, ack)
        .await
        .expect("the ack neither resolved nor dropped")
        .ok()
}

#[tokio::test]
async fn a_message_sent_during_the_final_answer_is_answered_in_the_same_turn() {
    let s = Steering::new();
    let opening = s.open("final answer, 1").await;
    let steer = delivered(s.send("steer")).await.expect("read");
    s.published("completed", 1).await;

    assert_eq!(steer.run_id, opening.run_id);
    assert_eq!(s.requests(), [vec!["final answer, 1"], vec!["steer"]]);
    assert_eq!(count_sub_type(&s.received, "started"), 1);
    let completed: serde_json::Value =
        serde_json::from_str(&only(&s.received, "completed").payload_json).expect("payload");
    assert_eq!(completed["num_turns"], 2, "both answers count: {completed}");
    assert_eq!(completed["usage"]["output_tokens"], 10, "{completed}");
    assert_eq!(completed["total_cost_usd"], 1.0, "{completed}");
    let usage = &completed["modelUsage"]["claude"];
    assert_eq!(usage["outputTokens"], 10, "{completed}");
}

#[tokio::test]
async fn a_message_read_after_a_tool_call_is_answered_once() {
    let s = Steering::new();
    s.open("tool").await;
    delivered(s.send("steer")).await.expect("read");
    s.published("completed", 1).await;

    assert_eq!(s.requests(), [["tool"], ["steer"]]);
}

#[tokio::test]
async fn several_messages_sent_during_the_final_answer_are_each_answered_once() {
    let s = Steering::new();
    s.open("final answer, 3").await;
    let steers = ["first", "second", "third"].map(|text| s.send(text));
    for steer in steers {
        delivered(steer).await.expect("read");
    }
    s.published("completed", 1).await;

    assert_eq!(
        s.requests(),
        [vec!["final answer, 3"], vec!["first", "second", "third"]]
    );
    assert_eq!(s.cost(), 1.0, "the turn holds both answers");
}

#[tokio::test]
async fn a_command_sent_during_the_final_answer_does_not_fail_the_turn() {
    let s = Steering::new();
    s.open("final answer, 1").await;
    delivered(s.send("/cost")).await.expect("read");
    s.published("completed", 1).await;

    assert_eq!(count_sub_type(&s.received, "retrying"), 0);
    assert_eq!(s.cost(), 1.0, "the turn holds both answers");
}

/// What the CLI refuses still gets its answer, in a turn of its own.
#[tokio::test]
async fn a_message_the_cli_drops_opens_the_next_turn() {
    let s = Steering::new();
    let opening = s.open("final answer, dropping 1").await;
    let steer = delivered(s.send("steer")).await.expect("read");
    s.published("completed", 2).await;

    assert_ne!(steer.run_id, opening.run_id);
    assert_eq!(
        s.requests(),
        [vec!["final answer, dropping 1"], vec!["steer"]]
    );
}

#[tokio::test]
async fn a_stop_leaves_an_unread_message_pending_and_unanswered() {
    let s = Steering::new();
    s.open("wait").await;
    let mut steer = s.send("steer");
    s.held_by_the_cli("steer").await;
    assert!(steer.try_recv().is_err(), "unread is not delivered");
    s.tx.try_send(AgentCommand::Stop {
        source: StopSource::User,
        run_id: None,
        ack: None,
    })
    .expect("channel open");
    assert!(delivered(steer).await.is_none(), "still pending");
    s.published("stopped", 1).await;
    assert_eq!(s.requests(), [["wait"]]);

    delivered(s.send("steer")).await.expect("redelivered");
    s.published("completed", 1).await;
    assert_eq!(s.requests(), [["wait"], ["steer"]]);
}

/// The CLI goes straight on to the message, which the retry then finds in the
/// session: sent again, it would be answered twice.
#[tokio::test]
async fn a_message_taken_after_a_failed_answer_is_left_to_the_retry() {
    let s = Steering::new();
    s.open("overloaded once").await;
    delivered(s.send("steer")).await.expect("read");
    s.published("completed", 1).await;

    assert_eq!(count_sub_type(&s.received, "retrying"), 1);
    assert_eq!(s.requests().last().expect("a retry"), &["overloaded once"]);
    assert_eq!(s.sessions(), 1, "the retry resumes the one holding it");
}

/// A CLI that dies holding the message took nothing.
#[tokio::test]
async fn a_message_unread_when_the_cli_crashes_stays_pending() {
    let s = Steering::new();
    s.open("crash holding one").await;
    assert!(delivered(s.send("steer")).await.is_none(), "still pending");
    s.published("completed", 1).await;

    assert_eq!(s.requests(), [["crash holding one"], ["crash holding one"]]);
}

/// The turn had answered its opening message, so the retry must not.
#[tokio::test]
async fn a_failure_after_the_read_retries_only_the_message() {
    let s = Steering::new();
    let opening = s.open("final answer, 1").await;
    let steer = delivered(s.send("crash once")).await.expect("read");
    s.published("completed", 1).await;

    assert_eq!(steer.run_id, opening.run_id);
    assert_eq!(
        s.requests(),
        [
            vec!["final answer, 1"],
            vec!["crash once"],
            vec!["crash once"]
        ]
    );
}

/// The replacement backend or sandbox redelivers what was never acked.
#[tokio::test]
async fn a_message_unread_when_the_service_dies_was_never_acked() {
    let s = Steering::new();
    s.open("wait").await;
    let steer = s.send("steer");
    s.held_by_the_cli("steer").await;
    let Steering { tx, _cancel, .. } = s;
    drop(tx);
    assert!(delivered(steer).await.is_none());
}

/// The answer is a message too, which the dispatcher holds while one is unacked.
#[tokio::test]
async fn an_open_question_does_not_wait_for_an_unread_message() {
    let s = Steering::new();
    s.open("question").await;
    delivered(s.send("steer")).await.expect("released");
    let prompt = s
        .agent_state
        .take_pending_prompt()
        .await
        .expect("the question is open");
    let _ = prompt.sender.send(PromptResponse::AskUserResponse {
        response: "yes".to_string(),
    });
    s.published("completed", 1).await;

    assert_eq!(s.requests(), [["question"], ["steer"]]);
}
