use super::*;
use crate::browser::fake_sandbox::{FakeSandbox, tab};
use crate::preview_tabs::PreviewTabTtl;

const TASK: &str = "task";
const HOUR: Duration = Duration::from_hours(1);

struct Replica {
    watches: BrowserWatches,
    tabs: Arc<PreviewTabs>,
    events: tokio::sync::broadcast::Receiver<Value>,
}

fn replica(sandbox: &Arc<FakeSandbox>) -> Replica {
    let tabs = Arc::new(PreviewTabs::new(PreviewTabTtl(HOUR)));
    Replica {
        watches: BrowserWatches::new(sandbox.clone(), ChangeWatch::new(), tabs.clone()),
        events: tabs.subscribe(),
        tabs,
    }
}

impl Replica {
    fn urls(&self) -> Vec<String> {
        let listing = self.tabs.list(TASK);
        let url = |tab: &PreviewTab| tab.nav_status["url"].as_str().unwrap().to_string();
        listing.tabs.iter().map(url).collect()
    }

    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .expect("an event")
            .unwrap()
    }

    async fn event(&mut self) -> (String, String) {
        let event = self.next().await;
        let field = |name: &str| event[name].as_str().unwrap().to_string();
        (field("type"), field("tabId"))
    }
}

fn is(kind: &str, tab_id: &str) -> (String, String) {
    (kind.to_string(), tab_id.to_string())
}

#[tokio::test]
async fn tabs_open_already_are_in_the_first_listing_on_every_replica() {
    let sandbox = FakeSandbox::start().await;
    sandbox
        .tabs
        .send_replace(vec![tab("a", "http://localhost:5173/", "App")]);
    for mut replica in [replica(&sandbox), replica(&sandbox)] {
        let leases = BrowserLeases::default();
        replica.watches.lease(&leases, TASK).await;
        assert_eq!(replica.urls(), ["http://localhost:5173/"]);
        // `opened` would raise the panel of whoever loads the page.
        assert_eq!(replica.event().await, is("navigated", "a"));
    }
}

#[tokio::test]
async fn only_a_browser_that_opens_raises_the_panel() {
    let sandbox = FakeSandbox::start().await;
    let mut replica = replica(&sandbox);
    let leases = BrowserLeases::default();
    replica.watches.lease(&leases, TASK).await;
    assert_eq!(replica.urls(), [""; 0]);

    let first = tab("a", "", "");
    sandbox.tabs.send_replace(vec![first.clone()]);
    assert_eq!(replica.event().await, is("opened", "a"));
    assert_eq!(replica.urls(), ["about:blank"]);

    sandbox
        .tabs
        .send_replace(vec![first, tab("b", "http://localhost/", "")]);
    assert_eq!(replica.event().await, is("navigated", "b"));

    sandbox
        .tabs
        .send_replace(vec![tab("b", "http://localhost/", "")]);
    assert_eq!(replica.event().await, is("closed", "a"));
    assert_eq!(replica.urls(), ["http://localhost/"]);
}

#[tokio::test]
async fn only_the_first_tab_of_a_browser_that_opens_is_revealed() {
    let sandbox = FakeSandbox::start().await;
    let mut opening = replica(&sandbox);
    let leases = BrowserLeases::default();
    opening.watches.lease(&leases, TASK).await;

    let (first, beside) = (tab("a", "http://x/", ""), tab("b", "http://y/", ""));
    for tabs in [
        vec![tab("a", "", "")],
        vec![first.clone()],
        vec![first, beside],
    ] {
        sandbox.tabs.send_replace(tabs);
        let event = opening.next().await;
        let revealed = (event["tabId"] == "a").then_some(Value::Bool(true));
        assert_eq!(event["snapshot"].get("reveal"), revealed.as_ref());
    }

    // Whoever comes to the Task later finds the tabs without a player.
    let mut later = replica(&sandbox);
    later.watches.lease(&leases, TASK).await;
    assert_eq!(later.next().await["snapshot"].get("reveal"), None);
}

/// Two connections looking at one Task cost its Sandbox one stream, and the
/// last to go takes the tabs with it.
#[tokio::test]
async fn a_task_is_watched_once_and_only_while_somebody_looks() {
    let sandbox = FakeSandbox::start().await;
    sandbox.tabs.send_replace(vec![tab("a", "http://x/", "")]);
    let mut replica = replica(&sandbox);
    let (one, other) = (BrowserLeases::default(), BrowserLeases::default());
    replica.watches.lease(&one, TASK).await;
    replica.watches.lease(&other, TASK).await;
    replica.watches.lease(&other, TASK).await;
    assert_eq!(*sandbox.calls.lock().unwrap(), ["WatchBrowserTabs"]);
    assert_eq!(replica.event().await, is("navigated", "a"));

    drop(one);
    assert_eq!(replica.urls(), ["http://x/"]);
    drop(other);
    assert_eq!(replica.urls(), [""; 0]);
    assert_eq!(replica.event().await, is("closed", "a"));
    tokio::time::timeout(Duration::from_secs(5), sandbox.tabs.closed())
        .await
        .expect("the Sandbox's stream ended");
}

#[tokio::test]
async fn a_connection_lets_go_of_the_task_it_looked_at_longest_ago() {
    let sandbox = FakeSandbox::start().await;
    let replica = replica(&sandbox);
    let leases = BrowserLeases::default();
    for index in 0..=MAX_LEASES {
        replica
            .watches
            .lease(&leases, &format!("task-{index}"))
            .await;
    }
    let watched = locked(&replica.watches.0.watched);
    assert_eq!(watched.len(), MAX_LEASES);
    assert!(!watched.contains_key("task-0"));
}

/// The client decodes a whole listing or none of it.
#[test]
fn a_tab_is_cut_to_what_the_contract_decodes() {
    let status = nav_status(&tab(
        "a",
        &format!("data:text/html,{}", "å".repeat(5000)),
        &"å".repeat(5000),
    ));
    assert_eq!(status["url"].as_str().unwrap().chars().count(), MAX_URL);
    assert_eq!(status["title"].as_str().unwrap().chars().count(), MAX_TITLE);
}
