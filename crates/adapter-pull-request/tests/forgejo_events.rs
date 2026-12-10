//! A real Forgejo's webhooks: an inline comment, the Task's reply on the same
//! file and line, and the reply's own webhook naming the Task, so it does not
//! echo; and a new pull request and its failed workflow run, each what a loop
//! opens a Task on. Runs when `FORGEJO_E2E_HOST` is set
//! (`scripts/forgejo-test-instance.sh start`); the instance must reach this
//! process at `FORGEJO_E2E_HOOK_HOST` (default `host.docker.internal`).

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests fail by panicking and say why they skipped"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::HeaderMap;
use chrono::Utc;
use moatless_adapter_model::capabilities::AdapterMessageReply;
use moatless_adapter_model::footer::render_footer;
use moatless_adapter_model::outbound::OutboundReply;
use moatless_adapter_model::test_support::{
    FakeAdmission, FakeAdmissionAnswer, InMemoryConnections, connection,
};
use moatless_adapter_pull_request::driver::DriverPullRequestAdapter;
use moatless_adapter_pull_request::inbound::{Inbound, inbound};
use moatless_adapter_pull_request::routing::{delivery_only_rule, opens_task};
use moatless_adapter_pull_request::subject::PullRequestSubject;
use moatless_adapter_pull_request::webhook::DriverWebhookIngress;
use moatless_ports::identity::MockGitHostTokenIssuer;
use moatless_ports::source_control::{
    HookTarget, NewInlineComment, NewPullRequest, PullRequestEvent, PullRequestEventKind,
    PullRequestEvents, PullRequests, SourceControlDriver, VerifiedDelivery, WebhookRequest,
};
use moatless_source_control::SourceControlDrivers;
use moatless_source_control_forgejo::{ForgejoDriverFactory, ForgejoHostConfig, HostConfigs};
use moatless_types::adapter::{AdapterKind, TaskBinding};
use moatless_types::http::HttpTimeouts;
use moatless_types::pull_request_key::{PULL_REQUEST_SUBJECT_KIND, pull_request_key};
use moatless_types::source_control::{
    PullRequestRef, SourceControlProviderKind, SourceControlRepo,
};
use tokio::sync::mpsc;

const TIMEOUTS: HttpTimeouts = HttpTimeouts {
    connect: Duration::from_secs(5),
    total: Duration::from_secs(30),
};
const FRONTEND: &str = "https://moatless.example.com";
const TASK: &str = "task-forgejo-e2e";
const SECRET: &str = "forgejo-e2e-webhook-secret";

/// The seeded instance, or `None` when no instance is configured.
struct Instance {
    host: String,
    token: String,
    repo: SourceControlRepo,
    drivers: Arc<SourceControlDrivers>,
    driver: Arc<SourceControlDriver>,
}

impl Instance {
    async fn new() -> Option<Self> {
        let host = std::env::var("FORGEJO_E2E_HOST").ok()?;
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} unset"));
        let token = var("FORGEJO_E2E_TOKEN");
        let ca_pem = std::fs::read_to_string(var("FORGEJO_E2E_CA")).unwrap();
        let full_name = var("FORGEJO_E2E_REPO");
        let (owner, name) = full_name.split_once('/').unwrap();
        let repo = SourceControlRepo::new(SourceControlProviderKind::Forgejo, &host, owner, name);

        let configs: HostConfigs = Arc::new(move |_host| {
            let ca_bundle_pem = Some(ca_pem.clone());
            Box::pin(async move {
                Ok(Some(ForgejoHostConfig {
                    ca_bundle_pem,
                    web_sign_in: None,
                }))
            })
        });
        let mut tokens = MockGitHostTokenIssuer::new();
        let issued = token.clone();
        tokens
            .expect_token()
            .returning(move |_, _| Ok(issued.clone()));
        let drivers = Arc::new(SourceControlDrivers::new([
            Arc::new(ForgejoDriverFactory::new(
                TIMEOUTS,
                TIMEOUTS.total,
                Arc::new(tokens),
                configs,
                Arc::new(|_host| Box::pin(async { Ok(None) })),
            )) as Arc<dyn moatless_ports::source_control::DriverFactory>,
        ]));
        let driver = drivers
            .for_host(SourceControlProviderKind::Forgejo, &host)
            .await
            .unwrap();
        Some(Self {
            host,
            token,
            repo,
            drivers,
            driver,
        })
    }

    fn pulls(&self) -> Arc<dyn PullRequests> {
        self.driver.pull_requests.clone().unwrap()
    }

    fn events(&self) -> Arc<dyn PullRequestEvents> {
        self.driver.events.clone().unwrap()
    }
}

/// Every webhook the instance delivers to this process, as received.
async fn listen() -> (u16, mpsc::Receiver<WebhookRequest>) {
    // Deliberately roomy: a test reads a handful of hooks, and a full buffer
    // only drops one the test would then time out waiting for.
    let (tx, rx) = mpsc::channel(256);
    let app = axum::Router::new().fallback(move |headers: HeaderMap, body: Bytes| {
        let tx = tx.clone();
        async move {
            let headers: BTreeMap<String, String> = headers
                .iter()
                .filter_map(|(name, value)| {
                    Some((
                        name.as_str().to_ascii_lowercase(),
                        value.to_str().ok()?.to_string(),
                    ))
                })
                .collect();
            let _ = tx
                .send(WebhookRequest {
                    headers,
                    body: body.to_vec(),
                })
                .await;
            "ok"
        }
    });
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, rx)
}

/// Admits each webhook as the backend's route does, then reads it the way the
/// delivery handler does, until one reports an event `wanted` picks.
struct Receiver {
    instance_host: String,
    hooks: mpsc::Receiver<WebhookRequest>,
    ingress: DriverWebhookIngress,
    admission: Arc<FakeAdmission>,
    events: Arc<dyn PullRequestEvents>,
    token: String,
}

impl Receiver {
    async fn until(&mut self, wanted: impl Fn(&PullRequestEvent) -> bool) -> PullRequestEvent {
        self.within(Duration::from_secs(60), wanted).await
    }

    async fn within(
        &mut self,
        wait: Duration,
        wanted: impl Fn(&PullRequestEvent) -> bool,
    ) -> PullRequestEvent {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let request = tokio::time::timeout_at(deadline, self.hooks.recv())
                .await
                .unwrap_or_else(|_| panic!("Forgejo delivered the webhook within {wait:?}"))
                .expect("the listener is running");
            self.ingress
                .receive(
                    SourceControlProviderKind::Forgejo,
                    &self.instance_host,
                    &request,
                )
                .await
                .expect("a webhook signed with the connection's secret is admitted");
            let admitted = self.admission.seen().pop().unwrap();
            let delivery: VerifiedDelivery =
                serde_json::from_value(admitted.payload["delivery"].clone()).unwrap();
            assert_eq!(
                admitted.event_id,
                format!("forgejo:{}:{}", self.instance_host, delivery.delivery_id)
            );
            let normalized = self
                .events
                .normalize(&delivery, Some(&self.token))
                .await
                .unwrap();
            if let Some(event) = normalized.into_iter().find(|event| wanted(event)) {
                return event;
            }
        }
    }
}

fn inline_comment(
    event: &PullRequestEvent,
) -> Option<&moatless_ports::source_control::InlineComment> {
    match &event.activity {
        PullRequestEventKind::InlineComment(comment) => Some(comment),
        _ => None,
    }
}

fn binding(pull_request: &PullRequestRef) -> TaskBinding {
    TaskBinding {
        id: "tb_forgejo".into(),
        task_id: TASK.into(),
        adapter_kind: AdapterKind::Forgejo,
        subject_kind: PULL_REQUEST_SUBJECT_KIND.into(),
        subject_key: pull_request_key(pull_request),
        connection_id: "conn_forgejo".into(),
        loop_id: None,
        destination_config: PullRequestSubject::from_ref(pull_request.clone())
            .destination_config(None),
        metadata: serde_json::json!({}),
        last_external_event_id: None,
        origin: "producer".into(),
        created_at: Utc::now(),
        last_event_at: Utc::now(),
        external_status: None,
        external_state_kind: None,
        external_status_raw: None,
        external_review_decision: None,
        external_mergeable_state: None,
        external_status_updated_at: None,
        active: true,
        deactivated_at: None,
        watching: true,
    }
}

#[tokio::test]
async fn an_inline_comment_reaches_the_task_and_its_reply_lands_on_the_same_line_without_echo() {
    let Some(instance) = Instance::new().await else {
        eprintln!("FORGEJO_E2E_HOST is unset; nothing to run against");
        return;
    };
    let pulls = instance.pulls();

    // A pull request of its own, so reruns against one instance never meet
    // an earlier run's comments.
    let branch = format!("events-{}", Utc::now().timestamp_millis());
    let client = client();
    let api = format!(
        "https://{}/api/v1/repos/{}/{}",
        instance.host,
        instance.repo.owner(),
        instance.repo.name()
    );
    let auth = format!("token {}", instance.token);
    client
        .post(format!("{api}/branches"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({"new_branch_name": branch, "old_branch_name": "main"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let path = format!("notes/{branch}.md");
    client
        .post(format!("{api}/contents/{path}"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "branch": branch,
            "content": "b25lCnR3bwp0aHJlZQo=",
            "message": "add notes",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let pr = pulls
        .create(
            &instance.repo,
            &NewPullRequest {
                title: format!("events e2e {branch}"),
                body: String::new(),
                head: branch.clone(),
                base: "main".into(),
                draft: false,
            },
            &instance.token,
        )
        .await
        .unwrap();
    let pull_request = PullRequestRef {
        provider: SourceControlProviderKind::Forgejo,
        host: instance.host.clone(),
        owner: instance.repo.owner().to_string(),
        repo: instance.repo.name().to_string(),
        number: pr.number,
    };

    // The hook the backend's provisioning installs, delivering here.
    let (mut receiver, conn) = receive(&instance).await;

    // A reviewer's inline comment arrives as a message for the Task.
    let posted = pulls
        .review_comment(
            &instance.repo,
            pr.number,
            &NewInlineComment {
                path: path.clone(),
                line: 2,
                body: "Why two?".into(),
            },
            &instance.token,
        )
        .await
        .unwrap();
    let event = receiver
        .until(|event| inline_comment(event).is_some_and(|c| c.id == posted.id))
        .await;
    let rule = delivery_only_rule(
        &conn,
        &format!("{}/{}", pull_request.owner, pull_request.repo),
    );
    let Inbound::Message { message, .. } = inbound(&event, None, &rule, "user-1".into(), FRONTEND)
    else {
        panic!("an inline comment is a message");
    };
    let target = format!("forgejo:rc:{}", posted.id);
    assert_eq!(message.external_event_id.as_deref(), Some(target.as_str()));
    assert_eq!(message.thread_properties["path"], serde_json::json!(path));
    assert_eq!(message.thread_properties["line"], serde_json::json!(2));
    assert!(message.text.contains("Why two?"));
    assert_eq!(message.source_task_id, None, "a reviewer wrote it");

    // `moat messages reply` answers it on the same file and line.
    let reply = OutboundReply {
        text: "Because three follows it.".into(),
        provenance: None,
        footer: render_footer(FRONTEND, TASK, Some("Forgejo e2e")),
        author_user_id: Some("user-1".into()),
        is_error: false,
        files: Vec::new(),
        presentation: None,
    };
    let replied = DriverPullRequestAdapter::new(instance.drivers.clone())
        .reply_to_message(&binding(&pull_request), &conn, None, &target, &reply)
        .await
        .unwrap()
        .expect("the reply names what it posted");
    let reply_id: u64 = replied
        .strip_prefix("forgejo:rc:")
        .expect("an inline comment is answered inline")
        .parse()
        .unwrap();
    let stored = pulls
        .inline_comment(&instance.repo, pr.number, None, reply_id, &instance.token)
        .await
        .unwrap()
        .expect("the reply is stored");
    assert_eq!(
        (stored.path.as_str(), stored.line),
        (path.as_str(), Some(2))
    );

    // Its own webhook names the Task, which routing reads as the Task's own.
    let echo = receiver
        .until(|event| inline_comment(event).is_some_and(|c| c.id == reply_id))
        .await;
    let Inbound::Message { message, .. } = inbound(&echo, None, &rule, "user-1".into(), FRONTEND)
    else {
        panic!("an inline comment is a message");
    };
    assert_eq!(message.source_task_id.as_deref(), Some(TASK));
    let bound = [binding(&pull_request)];
    let recipients = moatless_loops::bindings::recipients::resolve_recipients(
        &message.audience,
        &bound,
        moatless_loops::bindings::recipients::EventProvenance {
            made_by: message.source_task_id.as_deref(),
            parent_author_task_id: None,
            replies_to: &message.replies_to,
        },
    );
    assert!(recipients.is_empty(), "the Task hears its own reply back");
}

/// A client trusting the instance's CA.
fn client() -> reqwest::Client {
    #[expect(
        clippy::disallowed_methods,
        reason = "a test client: connect_timeout and timeout are set below"
    )]
    let builder = reqwest::Client::builder();
    builder
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .add_root_certificate(
            reqwest::Certificate::from_pem(
                std::fs::read(std::env::var("FORGEJO_E2E_CA").unwrap())
                    .unwrap()
                    .as_slice(),
            )
            .unwrap(),
        )
        .build()
        .unwrap()
}

/// A receiver for the hook installed on the instance's repository, delivering
/// here, and the connection it is verified under.
async fn receive(instance: &Instance) -> (Receiver, moatless_types::adapter::AdapterConnection) {
    let (port, hooks) = listen().await;
    let hook_host =
        std::env::var("FORGEJO_E2E_HOOK_HOST").unwrap_or_else(|_| "host.docker.internal".into());
    let url = format!(
        "http://{hook_host}:{port}/api/v1/adapters/forgejo/{}/webhook",
        instance.host
    );
    instance
        .events()
        .install_hook(
            &HookTarget::Repository(instance.repo.clone()),
            &url,
            SECRET,
            &instance.token,
        )
        .await
        .unwrap();
    let mut conn = connection("conn_forgejo", AdapterKind::Forgejo, &instance.host);
    conn.webhook_secret = Some(SECRET.into());
    let admission = Arc::new(FakeAdmission::new(FakeAdmissionAnswer::Admitted));
    let receiver = Receiver {
        instance_host: instance.host.clone(),
        hooks,
        ingress: DriverWebhookIngress::new(
            Arc::new(InMemoryConnections::new(vec![conn.clone()])),
            instance.drivers.clone(),
            admission.clone(),
        ),
        admission,
        events: instance.events(),
        token: instance.token.clone(),
    };
    (receiver, conn)
}

#[tokio::test]
async fn a_new_pull_request_and_its_failed_workflow_run_each_open_a_loops_task() {
    let Some(instance) = Instance::new().await else {
        eprintln!("FORGEJO_E2E_HOST is unset; nothing to run against");
        return;
    };
    let (mut receiver, conn) = receive(&instance).await;

    // A workflow of its own on a branch of its own, so it runs for this pull
    // request only and reruns never meet an earlier run.
    let stamp = Utc::now().timestamp_millis();
    let branch = format!("ci-{stamp}");
    let workflow = format!("fail-{stamp}.yml");
    let client = client();
    let api = format!(
        "https://{}/api/v1/repos/{}/{}",
        instance.host,
        instance.repo.owner(),
        instance.repo.name()
    );
    let auth = format!("token {}", instance.token);
    client
        .post(format!("{api}/branches"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({"new_branch_name": branch, "old_branch_name": "main"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    // on: [pull_request], one job on the `host` runner that runs `exit 1`.
    let definition = "b246IFtwdWxsX3JlcXVlc3RdCmpvYnM6CiAgdGVzdDoKICAgIHJ1bnMtb246IGhvc3QKICAgIHN0ZXBzOgogICAgICAtIHJ1bjogZXhpdCAxCiAgICAgICAgc2hlbGw6IHNoCg==";
    client
        .post(format!("{api}/contents/.forgejo/workflows/{workflow}"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "branch": branch,
            "content": definition,
            "message": "a workflow that fails",
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let pr = instance
        .pulls()
        .create(
            &instance.repo,
            &NewPullRequest {
                title: format!("ci e2e {branch}"),
                body: String::new(),
                head: branch.clone(),
                base: "main".into(),
                draft: false,
            },
            &instance.token,
        )
        .await
        .unwrap();
    let repository = format!("{}/{}", instance.repo.owner(), instance.repo.name());
    let loop_rule = |config: serde_json::Value| {
        let mut rule = delivery_only_rule(&conn, &repository);
        rule.id = "loop-forgejo-e2e".into();
        rule.adapter_config = Some(config);
        rule
    };

    // A `create_on: pr_opened` loop opens a Task on the opening.
    let opened = receiver
        .until(|event| {
            event.pull_request.number == pr.number
                && matches!(event.activity, PullRequestEventKind::Opened { .. })
        })
        .await;
    let review = loop_rule(serde_json::json!({}));
    let Inbound::Message { message, filter } =
        inbound(&opened, None, &review, "user-1".into(), FRONTEND)
    else {
        panic!("an opening is a message");
    };
    assert!(opens_task(
        message.external_event_id.as_deref(),
        Some(&review),
        &filter
    ));

    // A `create_on: check_run` loop naming the workflow opens one on its
    // failed run, which the runner reports through `action_run_failure`.
    let failed = receiver
        .within(Duration::from_secs(300), |event| {
            event.pull_request.number == pr.number
                && matches!(&event.activity, PullRequestEventKind::CiRun(run) if run.conclusion == "failure")
        })
        .await;
    let PullRequestEventKind::CiRun(run) = &failed.activity else {
        unreachable!("matched above");
    };
    assert_eq!(run.name, workflow);
    assert!(!run.post_merge);
    assert!(run.html_url.contains("/actions/runs/"), "{}", run.html_url);
    let fix_ci = loop_rule(serde_json::json!({
        "create_on": "check_run",
        "check_run": {"names": [workflow], "conclusions": ["failure"]}
    }));
    let Inbound::Message { message, filter } =
        inbound(&failed, None, &fix_ci, "user-1".into(), FRONTEND)
    else {
        panic!("a failed run of the loop's workflow is a message");
    };
    assert!(opens_task(
        message.external_event_id.as_deref(),
        Some(&fix_ci),
        &filter
    ));
    assert!(message.text.contains(&workflow), "{}", message.text);
    let Inbound::Message { message, filter } =
        inbound(&opened, None, &fix_ci, "user-1".into(), FRONTEND)
    else {
        panic!("an opening is a message");
    };
    assert!(
        !opens_task(message.external_event_id.as_deref(), Some(&fix_ci), &filter),
        "a check-run loop waits for its workflow"
    );
}

#[tokio::test]
async fn a_hook_missing_an_event_is_stale_until_deleted_and_created_again() {
    let Some(instance) = Instance::new().await else {
        eprintln!("FORGEJO_E2E_HOST is unset; nothing to run against");
        return;
    };
    let target = HookTarget::Repository(instance.repo.clone());
    let url = format!(
        "http://stale-{}.invalid/api/v1/adapters/forgejo/{}/webhook",
        Utc::now().timestamp_millis(),
        instance.host
    );
    let events = instance.events();
    let hook = events
        .install_hook(&target, &url, SECRET, &instance.token)
        .await
        .unwrap();
    assert!(hook.current, "a created hook holds every event");

    client()
        .patch(format!(
            "https://{}/api/v1/repos/{}/{}/hooks/{}",
            instance.host,
            instance.repo.owner(),
            instance.repo.name(),
            hook.id
        ))
        .header("Authorization", format!("token {}", instance.token))
        .json(&serde_json::json!({ "events": ["pull_request"] }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let listed = |hooks: Vec<moatless_ports::source_control::InstalledHook>| {
        hooks.into_iter().find(|listed| listed.url == url)
    };
    let stale = listed(events.hooks(&target, &instance.token).await.unwrap()).unwrap();
    assert!(!stale.current, "a hook missing an event is stale");

    events
        .delete_hook(&target, stale.id, &instance.token)
        .await
        .unwrap();
    assert!(listed(events.hooks(&target, &instance.token).await.unwrap()).is_none());
    let replaced = events
        .install_hook(&target, &url, SECRET, &instance.token)
        .await
        .unwrap();
    assert!(replaced.current);
    events
        .delete_hook(&target, replaced.id, &instance.token)
        .await
        .unwrap();
}
