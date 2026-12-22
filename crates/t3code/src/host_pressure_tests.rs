use std::time::Duration;

use chrono::{DateTime, Utc};
use moatless_core::change_feed::listing::EnvironmentIdentity;
use moatless_ports::task::MockTaskReader;
use moatless_types::sandbox::SandboxPressure;
use tokio::sync::mpsc;

use super::*;
use crate::change_watch::{ChangePoller, ChangeWatch};
use crate::dao::MockConversationDao;
use crate::review::tests::a_conversation;
use crate::rpc::envelope::RequestId;
use crate::rpc::outbound;
use crate::subscription::StreamSet;
use crate::workspace_listing::MockWorkspaceListing;

fn since() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(1_700_000_000_000).expect("in range")
}

fn near_limit() -> ResourcePressure {
    ResourcePressure {
        since: since(),
        used_bytes: 95,
        limit_bytes: 100,
    }
}

fn full_disk(sandbox_id: &str, task_ids: &[&str]) -> PressuredSandbox {
    PressuredSandbox {
        sandbox_id: sandbox_id.to_string(),
        task_ids: task_ids.iter().map(ToString::to_string).collect(),
        pressure: SandboxPressure {
            memory: None,
            oom_killed_at: None,
            disk: Some(near_limit()),
        },
    }
}

/// Reads for a viewer whose sidebar lists what `listed` returns now.
fn reads(listed: impl Fn() -> Vec<&'static str> + Send + Sync + 'static) -> T3Reads {
    let mut dao = MockConversationDao::new();
    dao.expect_list_followed_by_ids()
        .returning(move |_, task_ids| {
            Ok(listed()
                .into_iter()
                .filter(|id| task_ids.iter().any(|asked| asked == id))
                .map(a_conversation)
                .collect())
        });
    T3Reads::new(
        Arc::new(dao),
        Arc::new(MockWorkspaceListing::new()),
        Arc::new(MockTaskReader::new()),
        crate::poll_gate::PollGate::new(4),
    )
}

fn viewer() -> ScopeContext {
    ScopeContext::user("user-1".to_string())
}

#[tokio::test]
async fn an_entry_names_only_the_tasks_the_viewer_lists() {
    let payload = visible(
        &reads(|| vec!["mine"]),
        &viewer(),
        &[
            full_disk("shared", &["mine", "theirs"]),
            full_disk("private", &["hidden"]),
        ],
    )
    .await
    .expect("read");

    assert_eq!(
        payload["sandboxes"],
        json!([{
            "sandboxId": "shared",
            "threadIds": ["mine"],
            "memory": "none",
            "disk": "severe",
            "diskUsage": { "usedBytes": 95, "limitBytes": 100 },
            "severeSince": { "disk": 1_700_000_000_000_i64 }
        }])
    );
    for level in ["memory", "cpu", "io", "disk"] {
        assert_eq!(payload[level], "none", "{level} describes the machine");
    }
}

#[tokio::test]
async fn an_out_of_memory_kill_is_dated() {
    let mut sandbox = full_disk("s", &["mine"]);
    sandbox.pressure = SandboxPressure {
        memory: Some(near_limit()),
        oom_killed_at: Some(since()),
        disk: None,
    };

    let payload = visible(&reads(|| vec!["mine"]), &viewer(), &[sandbox])
        .await
        .expect("read");

    let entry = &payload["sandboxes"][0];
    assert_eq!(entry["memory"], "severe");
    assert_eq!(entry["oomKilledAt"], 1_700_000_000_000_i64);
    assert!(entry.get("diskUsage").is_none());
}

/// One subscriber's stream over channels the case drives.
struct Watching {
    pressured: watch::Sender<Option<PressuredSandboxes>>,
    listing: watch::Sender<Option<ListingHead>>,
    pushed: mpsc::Receiver<outbound::QueuedFrame>,
    _streams: StreamSet,
}

impl Watching {
    fn start(reads: T3Reads) -> Self {
        let pressured = watch::Sender::new(None);
        let listing = watch::Sender::new(Some(head(0)));
        let (frames, pushed) = outbound::channel(16);
        let mut streams = StreamSet::new(frames);
        let (pressure, heads) = (pressured.subscribe(), listing.subscribe());
        let id: RequestId = serde_json::from_value(json!("1")).expect("id");
        streams.start_produced(&id, None, move |sink| async move {
            watch_pressure(sink, reads, viewer(), pressure, heads).await;
            Ok(())
        });
        Self {
            pressured,
            listing,
            pushed,
            _streams: streams,
        }
    }

    fn publish(&self, sandboxes: Vec<PressuredSandbox>) {
        self.pressured.send_replace(Some(Arc::new(sandboxes)));
    }

    /// The sandboxes of the next event, `None` when a minute passes without
    /// one.
    async fn next(&mut self) -> Option<Value> {
        let frame = tokio::time::timeout(Duration::from_mins(1), self.pushed.recv())
            .await
            .ok()??
            .into_value();
        let event = &frame["values"][0];
        assert_eq!(event["type"], "hostPressureUpdated");
        Some(event["payload"]["sandboxes"].clone())
    }
}

fn head(position: i64) -> ListingHead {
    ListingHead {
        identity: EnvironmentIdentity::new("7667539899605483559:16384"),
        position,
    }
}

#[tokio::test(start_paused = true)]
async fn the_first_event_is_sent_calm_and_a_warning_clears() {
    let mut watching = Watching::start(reads(|| vec!["mine"]));

    watching.publish(Vec::new());
    assert_eq!(watching.next().await, Some(json!([])));

    watching.publish(vec![full_disk("s", &["mine"])]);
    let warned = watching.next().await.expect("warned");
    assert_eq!(warned[0]["threadIds"], json!(["mine"]));

    watching.publish(Vec::new());
    assert_eq!(watching.next().await, Some(json!([])));
}

#[tokio::test(start_paused = true)]
async fn another_viewers_sandbox_sends_nothing() {
    let mut watching = Watching::start(reads(Vec::new));
    watching.publish(Vec::new());
    assert_eq!(watching.next().await, Some(json!([])));

    watching.publish(vec![full_disk("s", &["theirs"])]);

    assert_eq!(watching.next().await, None);
}

#[tokio::test(start_paused = true)]
async fn losing_access_clears_a_standing_warning() {
    let access = watch::Sender::new(true);
    let granted = access.subscribe();
    let mut watching = Watching::start(reads(move || {
        if *granted.borrow() {
            vec!["mine"]
        } else {
            Vec::new()
        }
    }));
    watching.publish(vec![full_disk("s", &["mine"])]);
    assert!(watching.next().await.is_some());

    access.send_replace(false);
    watching.listing.send_replace(Some(head(1)));

    assert_eq!(watching.next().await, Some(json!([])));
}

/// A subscriber arriving after everyone left waits for a read of its own.
#[tokio::test]
async fn pressure_is_read_only_while_someone_listens_and_forgotten_after() {
    let mut dao = MockConversationDao::new();
    dao.expect_pressured_sandboxes()
        .times(1)
        .returning(|| Ok(vec![full_disk("s", &["mine"])]));
    let changes = ChangeWatch::new();
    let poller = ChangePoller::new(changes.clone(), Arc::new(dao));

    poller.poll_pressured().await.expect("unwatched pass");
    let pressured = changes.pressured();
    poller.poll_pressured().await.expect("watched pass");
    assert_eq!(
        pressured.borrow().as_ref().map(|found| found.len()),
        Some(1)
    );

    drop(pressured);
    poller.poll_pressured().await.expect("unwatched pass");
    assert!(changes.pressured().borrow().is_none());
}
