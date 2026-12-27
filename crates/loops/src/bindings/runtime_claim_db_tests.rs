//! [`RoutingService::claim_task_creation`] against a real database: one winner
//! while the claimed Task is open, a takeover once it has closed. Also the
//! claims and bindings [`RoutingService::route_inbound_message`] makes for an
//! Ongoing Loop.

use std::sync::{Arc, Mutex};

use chrono::Utc;
use sqlx::PgPool;

use moatless_adapter_model::error::AdapterError;
use moatless_ports::sandbox::SandboxWaker;
use moatless_ports::task::{
    MockMessageAcceptor, MockTaskOpener, MockTaskReader, MockTranscriptAppend, TaskDescriptor,
};
use moatless_ports::task::{SandboxProvision, TaskOpened};
use moatless_types::access_control::Scope;
use moatless_types::adapter::{
    AdapterConnection, AdapterKind, Audience, InboundMessage, MessageBufferConfig,
};
use moatless_types::agent::AgentProfile;
use moatless_types::loops::{RoutingMode, SubscriptionMatch};
use moatless_types::store::StoreError;
use moatless_types::task::TaskStatus;

use super::RoutingService;
use crate::loops::firing::receipts_dao::{EventReceipts, Receipt};

const KIND: &str = "pull_request";
const SUBJECT: &str = "soaplabs/repo#42";

struct UnusedWaker;

#[async_trait::async_trait]
impl SandboxWaker for UnusedWaker {
    async fn wake(&self, _task_id: &str) -> Result<(), String> {
        panic!("claiming never wakes a sandbox")
    }
}

struct AcceptingWaker;

#[async_trait::async_trait]
impl SandboxWaker for AcceptingWaker {
    async fn wake(&self, _task_id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// A task reader answering every Task as `status`, created by `created_by`.
fn tasks(status: TaskStatus, created_by: fn(&str) -> &'static str) -> MockTaskReader {
    let mut tasks = MockTaskReader::new();
    tasks.expect_describe().returning(move |task_id, _| {
        Ok(Some(TaskDescriptor {
            task_id: task_id.to_string(),
            status,
            name: None,
            owner_user_id: None,
            workspace_id: None,
            created_by: Some(created_by(task_id).to_string()),
            reporter_user_id: None,
            run_as_user_id: None,
            loop_id: None,
            ttl_minutes: 0,
        }))
    });
    tasks
}

/// A router whose task reader answers every Task as `status`.
fn routing(pool: PgPool, status: TaskStatus) -> Arc<RoutingService> {
    router(
        pool,
        tasks(status, |_| "alice"),
        MockTaskOpener::new(),
        Arc::new(UnusedWaker),
    )
}

/// Slack connection `pc_test` for workspace `T1`.
fn declared() -> moatless_core::declared_connections::DeclaredConnections {
    use moatless_core::declared_connections::{
        DeclaredConnection, DeclaredConnections, DeclaredProvider, SlackConnection,
    };
    DeclaredConnections {
        entries: vec![DeclaredConnection {
            key: "pc_test".into(),
            run_as: None,
            provider: DeclaredProvider::Slack(SlackConnection {
                workspace: "T1".into(),
                bot_token: "unused".into(),
                signing_secret: "unused".into(),
            }),
        }],
    }
}

fn router(
    pool: PgPool,
    tasks: MockTaskReader,
    task_creation: MockTaskOpener,
    sandbox_waker: Arc<dyn SandboxWaker>,
) -> Arc<RoutingService> {
    router_with(pool, tasks, task_creation, sandbox_waker, None)
}

fn router_with(
    pool: PgPool,
    tasks: MockTaskReader,
    task_creation: MockTaskOpener,
    sandbox_waker: Arc<dyn SandboxWaker>,
    adapters: Option<Arc<moatless_adapter_model::registry::Adapters>>,
) -> Arc<RoutingService> {
    let mut message_send = MockMessageAcceptor::new();
    message_send.expect_accept().returning(|_| Ok(()));
    router_sending(
        pool,
        tasks,
        task_creation,
        sandbox_waker,
        adapters,
        message_send,
    )
}

fn router_sending(
    pool: PgPool,
    tasks: MockTaskReader,
    task_creation: MockTaskOpener,
    sandbox_waker: Arc<dyn SandboxWaker>,
    adapters: Option<Arc<moatless_adapter_model::registry::Adapters>>,
    message_send: MockMessageAcceptor,
) -> Arc<RoutingService> {
    let mut transcript = MockTranscriptAppend::new();
    transcript
        .expect_find_author_on_subject()
        .returning(|_, _| Ok(None));
    transcript
        .expect_find_comment_author()
        .returning(|_| Ok(None));
    let connections =
        moatless_adapter_model::compose::adapter_connections(pool.clone(), &declared());
    crate::compose::loop_graph(pool).routing(crate::compose::RoutingInputs {
        adapter_connections: connections.routing(),
        own_events: Arc::new(crate::bindings::own_events::OwnEvents::new(
            Arc::new(transcript),
            None,
        )),
        tasks: Arc::new(tasks),
        task_creation: Arc::new(task_creation),
        message_send: Arc::new(message_send),
        sandbox_waker,
        adapters,
        message_buffer: MessageBufferConfig::default(),
        adapter_task_visibility: moatless_types::task::Visibility::Public,
    })
}

fn connection() -> AdapterConnection {
    AdapterConnection {
        id: "pc_test".into(),
        adapter_kind: AdapterKind::Github,
        connection_kind: "org".into(),
        scope_value: "soaplabs".into(),
        credential_ref: None,
        webhook_secret: None,
        transport_config: serde_json::json!({}),
        created_by: "alice".into(),
        scope: Scope::Global,
        owner_user_id: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn subscription() -> SubscriptionMatch {
    SubscriptionMatch {
        name: "gate-review".to_string(),
        id: "tr_claim".into(),
        adapter_kind: AdapterKind::Github,
        connection_id: "pc_test".into(),
        source_matcher: "soaplabs/repo".into(),
        source_name: None,
        routing_mode: RoutingMode::BySubject,
        event_filter: serde_json::json!([]),
        workspace_id: "ws-1".into(),
        prompt_template: None,
        task_name: None,
        tag_ids: vec![],
        memory_preload: Vec::new(),
        agent_properties: Default::default(),
        skills: Vec::new(),
        run_as_user_id: Some("alice".into()),
        agent_profile: AgentProfile::ClaudeCode,
        model: None,
        close_after_settled_days: None,
        settle_after_hours: None,
        node_selector: None,
        stop_when_done: None,
        room: None,
        message_buffer_seconds: None,
        output_schema: None,
        allow_direct_send: false,
        adapter_config: None,
        ongoing_task_id: None,
        close_task_on_close: false,
        notify_on_success: false,
        active: true,
        created_by: "alice".into(),
        scope: Scope::Global,
        owner_user_id: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

async fn claim(routing: &RoutingService, event: &str) -> Result<(), AdapterError> {
    routing
        .claim_task_creation(
            &connection(),
            &subscription(),
            KIND,
            SUBJECT,
            "github",
            Some(event),
        )
        .await
}

#[sqlx::test]
async fn a_second_claim_loses_while_the_claimed_task_is_open(pool: PgPool) {
    let routing = routing(pool, TaskStatus::Open);
    claim(&routing, "e1").await.expect("the first claim wins");
    routing
        .record_created_task("tr_claim", KIND, SUBJECT, "task-1")
        .await
        .unwrap();
    assert!(matches!(
        claim(&routing, "e2").await,
        Err(AdapterError::CreationClaimed { .. })
    ));
}

/// What lets a check-run trigger on a PR whose Task closed open a new one.
#[sqlx::test]
async fn a_claim_whose_task_closed_is_taken_over(pool: PgPool) {
    let routing = routing(pool, TaskStatus::Closed);
    claim(&routing, "e1").await.expect("the first claim wins");
    routing
        .record_created_task("tr_claim", KIND, SUBJECT, "task-1")
        .await
        .unwrap();
    claim(&routing, "e2")
        .await
        .expect("a closed Task's claim is taken over");
}

#[sqlx::test]
async fn a_released_claim_can_be_claimed_again(pool: PgPool) {
    let routing = routing(pool, TaskStatus::Open);
    claim(&routing, "e1").await.expect("the first claim wins");
    routing
        .release_task_creation("tr_claim", KIND, SUBJECT)
        .await
        .unwrap();
    claim(&routing, "e2")
        .await
        .expect("a released claim is free");
}

const THREAD_A: &str = "T1:C1:1700000000.000100";
const THREAD_B: &str = "T1:C1:1700000001.000100";

fn ongoing(ongoing_task_id: Option<&str>) -> SubscriptionMatch {
    SubscriptionMatch {
        routing_mode: RoutingMode::Ongoing,
        ongoing_task_id: ongoing_task_id.map(str::to_string),
        ..subscription()
    }
}

fn message(text: &str) -> InboundMessage {
    InboundMessage {
        adapter_kind: AdapterKind::Slack,
        source_id: "C1".into(),
        thread_id: None,
        message_thread_id: "1700000000.000100".into(),
        user_id: "alice".into(),
        author: None,
        sender_external_id: None,
        requester: None,
        text: text.into(),
        file_ids: Vec::new(),
        attachments: Vec::new(),
        thread_properties: serde_json::json!({}),
        adapter_context: serde_json::json!({}),
        external_event_id: None,
        source_task_id: None,
        audience: Audience::Everyone,
        replies_to: Vec::new(),
        event: None,
    }
}

/// Write the Loop row a Binding references.
async fn seed(routing: &RoutingService) {
    routing
        .loops
        .upsert_subscription(&ongoing(None))
        .await
        .unwrap();
}

async fn route(
    routing: &RoutingService,
    subscription: &SubscriptionMatch,
    thread: &str,
) -> Result<Option<String>, AdapterError> {
    routing
        .route_inbound_message(
            &connection(),
            subscription,
            message("alert"),
            "slack",
            "thread",
            thread,
            serde_json::json!({}),
        )
        .await
}

async fn bound_tasks(routing: &RoutingService, thread: &str) -> Vec<String> {
    let mut tasks: Vec<String> = routing
        .task_bindings
        .for_subject("slack", "thread", thread)
        .await
        .unwrap()
        .into_iter()
        .filter(moatless_types::adapter::TaskBinding::is_active)
        .map(|b| b.task_id)
        .collect();
    tasks.sort();
    tasks
}

/// Two alerts in different threads that both read the Loop before either set
/// its ongoing Task: the second loses the Loop's claim instead of opening a
/// second ongoing Task, and its retry reaches the first's.
#[sqlx::test]
async fn events_in_two_threads_open_one_ongoing_task(pool: PgPool) {
    let mut opener = MockTaskOpener::new();
    opener.expect_open().times(1).returning(|_| {
        Ok(TaskOpened {
            task_id: "task-ongoing".into(),
            provision: SandboxProvision::Started,
        })
    });
    let routing = router(
        pool.clone(),
        tasks(TaskStatus::Open, |_| "alice"),
        opener,
        Arc::new(AcceptingWaker),
    );
    seed(&routing).await;
    let stale = ongoing(None);

    let first = route(&routing, &stale, THREAD_A).await.unwrap();
    let second = route(&routing, &stale, THREAD_B).await;

    assert_eq!(first.as_deref(), Some("task-ongoing"));
    assert!(
        matches!(second, Err(AdapterError::CreationClaimed { .. })),
        "{second:?}"
    );
    assert!(bound_tasks(&routing, THREAD_B).await.is_empty());
}

/// Bind `task-a` to [`THREAD_A`], route an event there through an Ongoing Loop
/// whose ongoing Task is `task-ongoing`, and name the Tasks then bound.
async fn bound_after_an_event_on_a_held_thread(
    pool: PgPool,
    created_by: fn(&str) -> &'static str,
) -> Vec<String> {
    let routing = router(
        pool.clone(),
        tasks(TaskStatus::Open, created_by),
        MockTaskOpener::new(),
        Arc::new(AcceptingWaker),
    );
    seed(&routing).await;
    let subscription = ongoing(Some("task-ongoing"));
    routing
        .task_bindings
        .bind(
            &connection(),
            Some(&subscription),
            "task-a",
            "slack",
            "thread",
            THREAD_A,
            serde_json::json!({}),
            super::ORIGIN_ADAPTER_EVENT,
            None,
            &Default::default(),
        )
        .await
        .unwrap();

    route(&routing, &subscription, THREAD_A).await.unwrap();
    bound_tasks(&routing, THREAD_A).await
}

#[sqlx::test]
async fn the_ongoing_task_does_not_join_a_thread_its_user_holds(pool: PgPool) {
    assert_eq!(
        bound_after_an_event_on_a_held_thread(pool, |_| "alice").await,
        ["task-a"]
    );
}

#[sqlx::test]
async fn the_ongoing_task_joins_a_thread_another_user_holds(pool: PgPool) {
    let by_task = |task_id: &str| if task_id == "task-a" { "bob" } else { "alice" };
    assert_eq!(
        bound_after_an_event_on_a_held_thread(pool, by_task).await,
        ["task-a", "task-ongoing"]
    );
}

/// A router delivering to open Tasks, whose first turn to `failing_task` fails,
/// and the Tasks it handed a turn to, in order.
fn router_failing_once(
    pool: PgPool,
    failing_task: &'static str,
) -> (Arc<RoutingService>, Arc<Mutex<Vec<String>>>) {
    let accepted = Arc::new(Mutex::new(Vec::new()));
    let (log, mut failed) = (accepted.clone(), false);
    let mut message_send = MockMessageAcceptor::new();
    message_send.expect_accept().returning_st(move |turn| {
        if turn.task_id == failing_task && !failed {
            failed = true;
            return Err(StoreError::new("accept a turn"));
        }
        log.lock().unwrap().push(turn.task_id);
        Ok(())
    });
    let routing = router_sending(
        pool,
        tasks(TaskStatus::Open, |_| "alice"),
        MockTaskOpener::new(),
        Arc::new(AcceptingWaker),
        None,
        message_send,
    );
    (routing, accepted)
}

/// Deliver event `e1` to the Tasks bound to [`THREAD_A`].
async fn deliver_event(routing: &RoutingService) -> Result<Option<String>, AdapterError> {
    let event = InboundMessage {
        external_event_id: Some("e1".into()),
        ..message("alert")
    };
    routing
        .route_inbound_message(
            &connection(),
            &subscription(),
            event,
            "slack",
            "thread",
            THREAD_A,
            serde_json::json!({}),
        )
        .await
}

async fn bind_thread(routing: &RoutingService, task_id: &str) {
    routing
        .task_bindings
        .bind(
            &connection(),
            Some(&subscription()),
            task_id,
            "slack",
            "thread",
            THREAD_A,
            serde_json::json!({}),
            super::ORIGIN_ADAPTER_EVENT,
            None,
            &Default::default(),
        )
        .await
        .unwrap();
}

#[sqlx::test]
async fn an_event_whose_delivery_failed_is_delivered_once_by_its_retries(pool: PgPool) {
    let (routing, accepted) = router_failing_once(pool, "task-a");
    seed(&routing).await;
    bind_thread(&routing, "task-a").await;

    let failure = deliver_event(&routing).await.unwrap_err();
    assert!(failure.is_retryable(), "{failure}");
    deliver_event(&routing).await.expect("the retry delivers");
    deliver_event(&routing).await.expect("a repeat is skipped");

    assert_eq!(*accepted.lock().unwrap(), ["task-a"]);
}

/// Whichever Binding is walked first, the one that failed neither keeps the
/// event from the other nor makes the retry give it to the other twice.
#[sqlx::test]
async fn one_bindings_failure_neither_starves_nor_repeats_the_other(pool: PgPool) {
    let (routing, accepted) = router_failing_once(pool, "task-a");
    seed(&routing).await;
    for task_id in ["task-b", "task-a", "task-c"] {
        bind_thread(&routing, task_id).await;
    }

    deliver_event(&routing)
        .await
        .expect_err("a failed Binding fails the event, so it is retried");
    let mut reached = accepted.lock().unwrap().clone();
    reached.sort();
    assert_eq!(reached, ["task-b", "task-c"]);

    deliver_event(&routing).await.expect("the retry delivers");
    let mut reached = accepted.lock().unwrap().clone();
    reached.sort();
    assert_eq!(reached, ["task-a", "task-b", "task-c"]);
}

/// Answering success here would drop the event if the attempt holding it fails.
#[sqlx::test]
async fn an_event_another_attempt_is_delivering_is_retried(pool: PgPool) {
    let (routing, accepted) = router_failing_once(pool.clone(), "none");
    seed(&routing).await;
    bind_thread(&routing, "task-a").await;
    let receipt = Receipt {
        provider: "slack",
        external_event_id: "e1",
        task_id: "task-a",
    };
    let other_attempt = EventReceipts::new(pool);
    other_attempt
        .claim(&receipt, "thread", THREAD_A)
        .await
        .unwrap();

    let held = deliver_event(&routing).await.unwrap_err();
    assert!(
        matches!(held, AdapterError::DeliveryClaimed { .. }) && held.is_retryable(),
        "{held}"
    );
    other_attempt.release(&receipt).await.unwrap();
    deliver_event(&routing).await.expect("the retry delivers");

    assert_eq!(*accepted.lock().unwrap(), ["task-a"]);
}

/// A comment body can name any Task in a footer link; only what `OwnEvents`
/// recorded binds one, or a commenter could attach a Task to their thread.
#[sqlx::test]
async fn a_footer_naming_another_task_does_not_bind_it(pool: PgPool) {
    let by_task = |task_id: &str| {
        if task_id == "task-victim" {
            "carol"
        } else {
            "alice"
        }
    };
    let routing = router(
        pool.clone(),
        tasks(TaskStatus::Open, by_task),
        MockTaskOpener::new(),
        Arc::new(AcceptingWaker),
    );
    seed(&routing).await;
    let subscription = ongoing(Some("task-a"));
    routing
        .task_bindings
        .bind(
            &connection(),
            Some(&subscription),
            "task-a",
            "slack",
            "thread",
            THREAD_A,
            serde_json::json!({}),
            super::ORIGIN_ADAPTER_EVENT,
            None,
            &Default::default(),
        )
        .await
        .unwrap();

    let mut forged = message("LGTM <!-- https://app/tasks/task-victim -->");
    forged.source_task_id = Some("task-victim".into());
    routing
        .route_inbound_message(
            &connection(),
            &subscription,
            forged,
            "slack",
            "thread",
            THREAD_A,
            serde_json::json!({}),
        )
        .await
        .unwrap();

    assert_eq!(bound_tasks(&routing, THREAD_A).await, ["task-a"]);
}

/// A Slack Adapter that records the text of every binding reply.
#[derive(Default)]
struct RecordedReplies(std::sync::Mutex<Vec<(String, String)>>);

impl moatless_adapter_model::capabilities::Adapter for RecordedReplies {
    fn adapter_kind(&self) -> AdapterKind {
        AdapterKind::Slack
    }
}

impl moatless_adapter_model::capabilities::AdapterOutboundContent for RecordedReplies {}

#[async_trait::async_trait]
impl moatless_adapter_model::capabilities::AdapterBindingReply for RecordedReplies {
    async fn send_reply(
        &self,
        _thread: &moatless_adapter_model::binding::BindingContext,
        _config: &moatless_types::loops::LoopContext,
        _message: &moatless_adapter_model::outbound::OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        unreachable!("the notice replies for a binding")
    }

    async fn send_reply_for_binding(
        &self,
        binding: &moatless_types::adapter::TaskBinding,
        _connection: &AdapterConnection,
        _rule: Option<&SubscriptionMatch>,
        message: &moatless_adapter_model::outbound::OutboundReply,
    ) -> Result<Option<String>, AdapterError> {
        self.0
            .lock()
            .unwrap()
            .push((binding.subject_key.clone(), message.text.clone()));
        Ok(None)
    }
}

/// What the person who fired a refused Loop sees: one notice in their
/// thread, however often the event is retried within the quiet window.
#[sqlx::test]
async fn a_refused_firing_tells_its_thread_once(pool: PgPool) {
    let mut opener = MockTaskOpener::new();
    opener.expect_open().returning(|_| {
        Err(moatless_ports::task::TaskOpenError::Refused(
            "loop tr_claim: policy `prod` is not defined".into(),
        ))
    });
    let replies = Arc::new(RecordedReplies::default());
    let mut adapters = moatless_adapter_model::registry::Adapters::new();
    adapters.register_trait_object(replies.clone());
    adapters.register_binding_reply(replies.clone());
    let routing = router_with(
        pool,
        tasks(TaskStatus::Open, |_| "alice"),
        opener,
        Arc::new(UnusedWaker),
        Some(Arc::new(adapters)),
    );
    seed(&routing).await;

    for _ in 0..2 {
        let _ = route(&routing, &subscription(), THREAD_A).await;
    }

    let sent = replies.0.lock().unwrap().clone();
    assert_eq!(
        sent,
        [(
            THREAD_A.to_string(),
            "Moatless could not start the `gate-review` task for this: \
             loop tr_claim: policy `prod` is not defined"
                .to_string()
        )]
    );
}

const UNREAD_PULL_REQUEST: &str = "github:github.com/acme/private#7";

/// A [`crate::bindings::creation::PullRequestReadCheck`] that answers every read with `readable`, and
/// counts the reads it was asked for.
struct FixedRead {
    readable: bool,
    reads: std::sync::Mutex<Vec<moatless_types::source_control::PullRequestRef>>,
}

impl FixedRead {
    fn new(readable: bool) -> Self {
        Self {
            readable,
            reads: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl crate::bindings::creation::PullRequestReadCheck for FixedRead {
    async fn check(
        &self,
        _ctx: &moatless_types::access_control::ScopeContext,
        _task_id: &str,
        pull_request: &moatless_types::source_control::PullRequestRef,
    ) -> Result<serde_json::Value, AdapterError> {
        self.reads.lock().unwrap().push(pull_request.clone());
        if self.readable {
            Ok(serde_json::json!({
                "owner": pull_request.owner,
                "repo": pull_request.repo,
                "pr_number": pull_request.number,
            }))
        } else {
            Err(
                moatless_adapter_model::error::SharedAdapterError::NotFound("pull request".into())
                    .into(),
            )
        }
    }
}

/// `bob` reads `task-b` only.
fn bob_reads_task_b() -> Arc<MockTaskReader> {
    let mut tasks = MockTaskReader::new();
    tasks.expect_describe().returning(|task_id, ctx| {
        Ok(
            (task_id == "task-b" && ctx.user_id == "bob").then(|| TaskDescriptor {
                task_id: task_id.to_string(),
                status: TaskStatus::Open,
                name: None,
                owner_user_id: Some("bob".to_string()),
                workspace_id: None,
                created_by: Some("bob".to_string()),
                reporter_user_id: None,
                run_as_user_id: None,
                loop_id: None,
                ttl_minutes: 0,
            }),
        )
    });
    Arc::new(tasks)
}

fn declared_one(
    key: &str,
    provider: moatless_core::declared_connections::DeclaredProvider,
) -> moatless_core::declared_connections::DeclaredConnections {
    use moatless_core::declared_connections::{DeclaredConnection, DeclaredConnections};
    DeclaredConnections {
        entries: vec![DeclaredConnection {
            key: key.into(),
            run_as: None,
            provider,
        }],
    }
}

fn github_acme() -> moatless_core::declared_connections::DeclaredProvider {
    moatless_core::declared_connections::DeclaredProvider::Github(
        moatless_core::declared_connections::GithubConnection {
            host: "github.com".into(),
            organizations: vec!["acme".into()],
            webhook_secret: None,
        },
    )
}

fn binding_request(
    adapter_kind: AdapterKind,
    connection_id: &str,
    subject_kind: &str,
    subject_key: &str,
) -> moatless_api_schemas::bindings::CreateTaskBindingRequest {
    moatless_api_schemas::bindings::CreateTaskBindingRequest {
        adapter_kind,
        connection_id: connection_id.into(),
        loop_id: None,
        subject_kind: subject_kind.into(),
        subject_key: subject_key.into(),
        destination_config: None,
        metadata: None,
        origin: None,
        close_task_on_close: false,
    }
}

/// A pull request the caller cannot read gets no row, so its events never reach
/// the caller's Task.
#[sqlx::test]
async fn an_api_binding_on_an_unread_pull_request_is_refused(pool: PgPool) {
    let connections = moatless_adapter_model::compose::adapter_connections(
        pool.clone(),
        &declared_one("pc_github", github_acme()),
    );
    let administration = connections.administration();
    let bob = moatless_types::access_control::ScopeContext::user("bob");
    let connection = administration.for_auth(&bob, "pc_github").await.unwrap();
    let tasks = bob_reads_task_b();

    let turns = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorded = turns.clone();
    let mut message_send = MockMessageAcceptor::new();
    message_send.expect_accept().returning(move |turn| {
        recorded.lock().unwrap().push((turn.task_id, turn.text));
        Ok(())
    });

    let graph = crate::compose::loop_graph(pool);
    let routing = graph.routing(crate::compose::RoutingInputs {
        adapter_connections: connections.routing(),
        own_events: Arc::new(crate::bindings::own_events::OwnEvents::new(
            Arc::new(MockTranscriptAppend::new()),
            None,
        )),
        tasks: tasks.clone(),
        task_creation: Arc::new(MockTaskOpener::new()),
        message_send: Arc::new(message_send),
        sandbox_waker: Arc::new(AcceptingWaker),
        adapters: None,
        message_buffer: MessageBufferConfig::default(),
        adapter_task_visibility: moatless_types::task::Visibility::Public,
    });

    graph
        .bindings()
        .bind(
            &connection,
            None,
            "task-a",
            "github",
            KIND,
            UNREAD_PULL_REQUEST,
            serde_json::json!({}),
            super::ORIGIN_CONNECTED_THREAD,
            None,
            &Default::default(),
        )
        .await
        .unwrap();

    let reads = FixedRead::new(false);
    crate::bindings::creation::create_task_binding(
        tasks.as_ref(),
        &graph.bindings(),
        &administration,
        &graph.loops(),
        &reads,
        &bob,
        "task-b",
        binding_request(AdapterKind::Github, "pc_github", KIND, UNREAD_PULL_REQUEST),
    )
    .await
    .expect_err("the route refuses a pull request its caller cannot read");
    assert_eq!(reads.reads.lock().unwrap().len(), 1);

    let rows = graph
        .bindings()
        .for_subject("github", KIND, UNREAD_PULL_REQUEST)
        .await
        .unwrap();
    let bound: Vec<&str> = rows.iter().map(|row| row.task_id.as_str()).collect();
    assert_eq!(bound, ["task-a"]);

    // A zero window, so `fan_out` delivers rather than buffers for a minute.
    let delivery_only = SubscriptionMatch {
        message_buffer_seconds: Some(0),
        ..moatless_adapter_model::loops::delivery_only_subscription(
            &connection,
            AdapterKind::Github,
            "acme/private",
        )
    };
    let event = InboundMessage {
        adapter_kind: AdapterKind::PullRequest,
        source_id: "acme/private".into(),
        user_id: "mallory".into(),
        ..message("secret review")
    };
    routing
        .fan_out(
            &connection,
            &delivery_only,
            &event,
            super::Fanout {
                adapter_label: "pull_request",
                binding_provider: "github",
                subject_kind: KIND,
                subject_key: UNREAD_PULL_REQUEST,
                bindings: rows,
                made_by: None,
                new_task_binding_id: None,
            },
        )
        .await
        .unwrap();

    let turns = turns.lock().unwrap();
    assert!(
        !turns.iter().any(|(task_id, _)| task_id == "task-b"),
        "{turns:?}"
    );
}

/// The port answers for the pull request the key names, and a readable one is
/// bound.
#[sqlx::test]
async fn an_api_binding_on_a_readable_pull_request_is_written(pool: PgPool) {
    let connections = moatless_adapter_model::compose::adapter_connections(
        pool.clone(),
        &declared_one("pc_github", github_acme()),
    );
    let administration = connections.administration();
    let bob = moatless_types::access_control::ScopeContext::user("bob");
    let tasks = bob_reads_task_b();
    let graph = crate::compose::loop_graph(pool);

    let reads = FixedRead::new(true);
    let saved = crate::bindings::creation::create_task_binding(
        tasks.as_ref(),
        &graph.bindings(),
        &administration,
        &graph.loops(),
        &reads,
        &bob,
        "task-b",
        binding_request(AdapterKind::Github, "pc_github", KIND, UNREAD_PULL_REQUEST),
    )
    .await
    .expect("a readable pull request binds");

    assert_eq!(saved.task_id, "task-b");
    let reads = reads.reads.lock().unwrap();
    assert_eq!(
        reads
            .iter()
            .map(|pr| (pr.owner.as_str(), pr.repo.as_str(), pr.number))
            .collect::<Vec<_>>(),
        [("acme", "private", 7)]
    );
}

/// The stored destination is the checked pull request's, and a request naming
/// another one, an acting user or another kind of subject writes no row.
#[sqlx::test]
async fn an_api_binding_is_addressed_by_its_checked_key(pool: PgPool) {
    let connections = moatless_adapter_model::compose::adapter_connections(
        pool.clone(),
        &declared_one("pc_github", github_acme()),
    );
    let administration = connections.administration();
    let bob = moatless_types::access_control::ScopeContext::user("bob");
    let tasks = bob_reads_task_b();
    let graph = crate::compose::loop_graph(pool);
    let bindings = graph.bindings();
    let loops = graph.loops();
    let reads = FixedRead::new(true);
    let bind = |edit: fn(&mut moatless_api_schemas::bindings::CreateTaskBindingRequest)| {
        let mut request =
            binding_request(AdapterKind::Github, "pc_github", KIND, UNREAD_PULL_REQUEST);
        edit(&mut request);
        crate::bindings::creation::create_task_binding(
            tasks.as_ref(),
            &bindings,
            &administration,
            &loops,
            &reads,
            &bob,
            "task-b",
            request,
        )
    };

    let refused = [
        bind(|request| {
            request.destination_config =
                Some(serde_json::json!({ "owner": "acme", "repo": "other", "pr_number": 7 }));
        })
        .await,
        bind(|request| {
            request.destination_config = Some(serde_json::json!({ "filter_user_id": "alice" }));
        })
        .await,
        bind(|request| request.metadata = Some(serde_json::json!({ "filter_user_id": "alice" })))
            .await,
        bind(|request| request.subject_kind = "thread".into()).await,
    ];
    for error in refused.map(|result| result.expect_err("the request is refused")) {
        assert!(
            matches!(
                error,
                AdapterError::Shared(
                    moatless_adapter_model::error::SharedAdapterError::BadRequest(_)
                )
            ),
            "{error:?}"
        );
    }
    assert!(bindings.for_task("task-b").await.unwrap().is_empty());

    let expected = serde_json::json!({ "owner": "acme", "repo": "private", "pr_number": 7 });
    let omitted = bind(|_| {}).await.expect("no destination binds");
    assert_eq!(omitted.destination_config, expected);
    let matching = bind(|request| {
        request.destination_config = Some(serde_json::json!({ "owner": "acme", "pr_number": 7 }));
    })
    .await
    .expect("a destination agreeing with the key binds");
    assert_eq!(matching.destination_config, expected);
}

/// A key that names no pull request is a bad request, not a skipped check.
#[sqlx::test]
async fn an_api_binding_on_an_unparseable_pull_request_key_is_a_bad_request(pool: PgPool) {
    let connections = moatless_adapter_model::compose::adapter_connections(
        pool.clone(),
        &declared_one("pc_github", github_acme()),
    );
    let graph = crate::compose::loop_graph(pool);
    let reads = FixedRead::new(true);

    let error = crate::bindings::creation::create_task_binding(
        bob_reads_task_b().as_ref(),
        &graph.bindings(),
        &connections.administration(),
        &graph.loops(),
        &reads,
        &moatless_types::access_control::ScopeContext::user("bob"),
        "task-b",
        binding_request(AdapterKind::Github, "pc_github", KIND, "not-a-pull-request"),
    )
    .await
    .expect_err("an unparseable key is refused");

    assert!(
        matches!(
            error,
            AdapterError::Shared(moatless_adapter_model::error::SharedAdapterError::BadRequest(_))
        ),
        "{error:?}"
    );
    assert!(reads.reads.lock().unwrap().is_empty());
}

/// A Slack subject has no per-user read, so the route asks the port nothing.
#[sqlx::test]
async fn an_api_binding_on_a_slack_subject_skips_the_pull_request_read(pool: PgPool) {
    let connections = moatless_adapter_model::compose::adapter_connections(
        pool.clone(),
        &declared_one(
            "pc_slack",
            moatless_core::declared_connections::DeclaredProvider::Slack(
                moatless_core::declared_connections::SlackConnection {
                    workspace: "T0001".into(),
                    bot_token: "xoxb-test".into(),
                    signing_secret: "secret".into(),
                },
            ),
        ),
    );
    let graph = crate::compose::loop_graph(pool);
    let reads = FixedRead::new(false);

    crate::bindings::creation::create_task_binding(
        bob_reads_task_b().as_ref(),
        &graph.bindings(),
        &connections.administration(),
        &graph.loops(),
        &reads,
        &moatless_types::access_control::ScopeContext::user("bob"),
        "task-b",
        binding_request(
            AdapterKind::Slack,
            "pc_slack",
            "thread",
            "C0001:1700000000.000100",
        ),
    )
    .await
    .expect("a Slack subject binds with no subject check");

    assert!(reads.reads.lock().unwrap().is_empty());
}

/// A Forgejo login is per user and host, so a Forgejo pull request is checked
/// like a GitHub one.
#[sqlx::test]
async fn an_api_binding_on_a_forgejo_pull_request_asks_the_read_port(pool: PgPool) {
    const FORGEJO_PULL_REQUEST: &str = "forgejo:git.example.com/acme/private#7";
    let connections = moatless_adapter_model::compose::adapter_connections(
        pool.clone(),
        &declared_one(
            "pc_forgejo",
            moatless_core::declared_connections::DeclaredProvider::Forgejo(
                moatless_core::declared_connections::ForgejoConnection {
                    host: "git.example.com".into(),
                    oauth: None,
                    bot: None,
                    webhook_secret: "secret".into(),
                    organizations: vec!["acme".into()],
                    ca_bundle_pem: None,
                    webhook_base_url: None,
                },
            ),
        ),
    );
    let graph = crate::compose::loop_graph(pool);
    let reads = FixedRead::new(false);

    crate::bindings::creation::create_task_binding(
        bob_reads_task_b().as_ref(),
        &graph.bindings(),
        &connections.administration(),
        &graph.loops(),
        &reads,
        &moatless_types::access_control::ScopeContext::user("bob"),
        "task-b",
        binding_request(
            AdapterKind::Forgejo,
            "pc_forgejo",
            KIND,
            FORGEJO_PULL_REQUEST,
        ),
    )
    .await
    .expect_err("an unread Forgejo pull request is refused");

    assert_eq!(reads.reads.lock().unwrap().len(), 1);
    assert!(
        graph
            .bindings()
            .for_subject("forgejo", KIND, FORGEJO_PULL_REQUEST)
            .await
            .unwrap()
            .is_empty()
    );
}
