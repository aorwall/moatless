//! The agent browser's tabs, in the preview tabs of a Task somebody is
//! looking at.
//!
//! Every replica reads them from the Task's Sandbox itself, over one stream
//! per watched Task, so no replica learns of a tab from another.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use chrono::Utc;
use futures::StreamExt;
use sandbox_proto::BrowserTab;
use sandbox_proto::client::{SandboxConnector, classify_grpc_error};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::debug;

use crate::change_watch::ChangeWatch;
use crate::preview::publish_closed;
use crate::preview::publish_put;
use crate::preview_tabs::{PreviewTab, PreviewTabs};
use moatless_ports::sandbox::SandboxError;

/// How long a listing waits for the Sandbox's first answer. A tab open before
/// the client looked belongs in its listing; as an event it raises the panel.
const SEED_WAIT: Duration = Duration::from_secs(3);
/// The shortest gap between two tries to reach a Sandbox.
const RETRY_AFTER: Duration = Duration::from_secs(10);
const RECONNECT_AFTER: Duration = Duration::from_secs(1);
/// How many Tasks one connection holds a watch on. The client reads a listing
/// again five minutes after it leaves a thread, so only a viewer opening more
/// threads than this in that time misses a tab.
const MAX_LEASES: usize = 32;
/// The contract's own limits, in characters; a longer value fails the
/// client's decode of the whole listing.
const MAX_URL: usize = 2048;
const MAX_TITLE: usize = 512;

/// The Tasks this replica watches the browser of, each while a connection
/// holds its [`Watch`].
#[derive(Clone)]
pub struct BrowserWatches(Arc<Inner>);

struct Inner {
    sandboxes: Arc<dyn SandboxConnector>,
    changes: ChangeWatch,
    tabs: Arc<PreviewTabs>,
    watched: Mutex<HashMap<String, Weak<Watch>>>,
}

/// One Task's browser being watched. Dropping the last takes its tabs out of
/// the listing.
pub(crate) struct Watch {
    task_id: String,
    inner: Arc<Inner>,
    /// Whether the Sandbox has answered, or could not be reached.
    seeded: watch::Receiver<bool>,
    _stop: DropGuard,
}

/// The watches one connection holds, oldest first.
#[derive(Clone, Default)]
pub(crate) struct BrowserLeases(Arc<Mutex<VecDeque<Arc<Watch>>>>);

impl std::fmt::Debug for BrowserLeases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("BrowserLeases")
            .field(&locked(&self.0).len())
            .finish()
    }
}

impl BrowserWatches {
    pub(crate) fn new(
        sandboxes: Arc<dyn SandboxConnector>,
        changes: ChangeWatch,
        tabs: Arc<PreviewTabs>,
    ) -> Self {
        Self(Arc::new(Inner {
            sandboxes,
            changes,
            tabs,
            watched: Mutex::default(),
        }))
    }

    /// Watch `task_id` for as long as `leases` lives, and wait up to
    /// [`SEED_WAIT`] for the tabs open now.
    ///
    /// The caller has checked that the viewer may watch.
    pub(crate) async fn lease(&self, leases: &BrowserLeases, task_id: &str) {
        let watch = self.watch(task_id);
        let mut seeded = watch.seeded.clone();
        // Dropped outside the lock: the last holder of an evicted watch
        // publishes that its tabs closed.
        let evicted = {
            let mut held = locked(&leases.0);
            held.retain(|held| held.task_id != task_id);
            held.push_back(watch);
            (held.len() > MAX_LEASES).then(|| held.pop_front())
        };
        drop(evicted);
        let _timed_out = tokio::time::timeout(SEED_WAIT, seeded.wait_for(|seeded| *seeded))
            .await
            .is_err();
    }

    fn watch(&self, task_id: &str) -> Arc<Watch> {
        let mut watched = locked(&self.0.watched);
        if let Some(watch) = watched.get(task_id).and_then(Weak::upgrade) {
            return watch;
        }
        let (seed, seeded) = watch::channel(false);
        let stop = CancellationToken::new();
        let watch = Arc::new(Watch {
            task_id: task_id.to_string(),
            inner: self.0.clone(),
            seeded,
            _stop: stop.clone().drop_guard(),
        });
        watched.insert(task_id.to_string(), Arc::downgrade(&watch));
        let follower = follow(
            self.0.clone(),
            task_id.to_string(),
            Arc::downgrade(&watch),
            seed,
        );
        tokio::spawn(stop.run_until_cancelled_owned(follower));
        watch
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut watched = locked(&self.inner.watched);
        // A newer watch on the Task took over the tabs.
        if watched
            .get(&self.task_id)
            .is_none_or(|watch| watch.strong_count() > 0)
        {
            return;
        }
        watched.remove(&self.task_id);
        reconcile(&self.inner.tabs, &self.task_id, Vec::new(), false);
    }
}

/// Keep `task_id`'s listing at what its Sandbox reports, until cancelled.
async fn follow(inner: Arc<Inner>, task_id: String, watch: Weak<Watch>, seed: watch::Sender<bool>) {
    let mut changes = inner.changes.thread(&task_id);
    // Upgraded per write, so nothing is written after a dropped `Watch`.
    let publish = |tabs: Vec<BrowserTab>| {
        if let Some(_watch) = watch.upgrade() {
            let seeding = !*seed.borrow();
            reconcile(&inner.tabs, &task_id, tabs, seeding);
            seed.send_replace(true);
        }
    };
    loop {
        changes.mark_unchanged();
        match read_lists(inner.sandboxes.as_ref(), &task_id, &publish).await {
            // A connection that broke says nothing of the browser, whose tabs
            // stay listed until the Sandbox cannot be reached either.
            Ok(()) => tokio::time::sleep(RECONNECT_AFTER).await,
            Err(error) => {
                debug!(%error, task_id, "No agent browser to watch");
                publish(Vec::new());
                tokio::time::sleep(RETRY_AFTER).await;
                // A Sandbox starts to run a turn and a turn moves the Task's
                // feed, so a stopped one is asked about only then.
                if changes.changed().await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Publish every tab list the Sandbox sends. An error is a Sandbox that sent
/// none.
async fn read_lists(
    sandboxes: &dyn SandboxConnector,
    task_id: &str,
    publish: &(impl Fn(Vec<BrowserTab>) + Sync),
) -> Result<(), SandboxError> {
    const OPERATION: &str = "watch browser tabs";
    let client = sandboxes.sandbox_client(task_id).await?;
    let mut lists = client
        .watch_browser_tabs(task_id.to_string())
        .await
        .map_err(|status| classify_grpc_error(status, OPERATION))?;
    let first = lists
        .next()
        .await
        .unwrap_or_else(|| Err(tonic::Status::unavailable("the stream ended")))
        .map_err(|status| classify_grpc_error(status, OPERATION))?;
    publish(first.tabs);
    while let Some(Ok(list)) = lists.next().await {
        publish(list.tabs);
    }
    Ok(())
}

/// Make `open` the agent browser's tabs on `task_id`, telling this replica's
/// subscribers what changed.
///
/// Only the first tab of a browser is `opened` and revealed, which raise the
/// client's panel or its floating player: a page the agent opens beside it
/// would take the viewer off the tab they are on.
fn reconcile(tabs: &PreviewTabs, task_id: &str, open: Vec<BrowserTab>, seeding: bool) {
    let mut held = tabs.list(task_id).tabs;
    held.retain(|tab| tab.streamed);
    let mut event = if held.is_empty() && !seeding {
        "opened"
    } else {
        "navigated"
    };
    for tab in &held {
        if !open.iter().any(|open| open.tab_id == tab.tab_id) {
            publish_closed(tabs, task_id, tabs.remove(task_id, &tab.tab_id));
        }
    }
    for tab in open {
        let nav_status = nav_status(&tab);
        let known = held.iter().find(|held| held.tab_id == tab.tab_id);
        if known.is_some_and(|known| known.nav_status == nav_status) {
            continue;
        }
        // Kept while the tab lives, or a client that hears of it only at its
        // second event never shows it.
        let reveal = known.map_or(event == "opened", |known| known.reveal);
        publish_put(
            tabs,
            PreviewTab {
                thread_id: task_id.to_string(),
                tab_id: tab.tab_id,
                nav_status,
                can_go_back: false,
                can_go_forward: false,
                viewport: None,
                streamed: true,
                reveal,
                updated_at: Utc::now().to_rfc3339(),
            },
            event,
        );
        event = "navigated";
    }
}

fn nav_status(tab: &BrowserTab) -> Value {
    let cut = |value: &str, max| value.chars().take(max).collect::<String>();
    let url = match tab.url.trim() {
        "" => "about:blank",
        url => url,
    };
    json!({ "_tag": "Success", "url": cut(url, MAX_URL), "title": cut(&tab.title, MAX_TITLE) })
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[path = "tabs_tests.rs"]
mod tests;
