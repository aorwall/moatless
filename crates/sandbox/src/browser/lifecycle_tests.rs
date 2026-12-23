use std::collections::HashSet;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use super::*;

/// Chromium's side of one connection: answers every command with a session id
/// and records it, and sends what the test gives it.
struct FakeChromium {
    url: String,
    commands: mpsc::Receiver<(String, Value)>,
    events: mpsc::Sender<Value>,
}

impl FakeChromium {
    async fn listen() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (command_tx, commands) = mpsc::channel(64);
        let (events, mut event_rx) = mpsc::channel::<Value>(64);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            loop {
                tokio::select! {
                    event = event_rx.recv() => {
                        let Some(event) = event else { return };
                        socket.send(Message::text(event.to_string())).await.unwrap();
                    }
                    message = socket.next() => {
                        let Some(Ok(Message::Text(text))) = message else { return };
                        let command: Value = serde_json::from_str(&text).unwrap();
                        let reply = json!({ "id": command["id"], "result": { "sessionId": "s1" } });
                        socket.send(Message::text(reply.to_string())).await.unwrap();
                        let method = command["method"].as_str().unwrap().to_string();
                        let _ = command_tx.try_send((method, command["params"].clone()));
                    }
                }
            }
        });
        Self {
            url,
            commands,
            events,
        }
    }

    /// Wait for `method`, returning the methods that came before it.
    async fn expect(&mut self, method: &str) -> Vec<String> {
        let mut before = Vec::new();
        let found = async {
            loop {
                let (next, _) = self.commands.recv().await.unwrap();
                if next == method {
                    return;
                }
                before.push(next);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), found)
            .await
            .unwrap_or_else(|_| panic!("no {method}"));
        before
    }

    fn frame(&self, number: u8) {
        self.frame_taken_at(number, f64::from(number));
    }

    fn frame_taken_at(&self, number: u8, seconds: f64) {
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode([number]);
        let event = json!({
            "sessionId": "s1",
            "method": "Page.screencastFrame",
            "params": {
                "data": data,
                "sessionId": number,
                "metadata": { "deviceWidth": 1280, "deviceHeight": 720, "timestamp": seconds },
            },
        });
        self.events.try_send(event).unwrap();
    }
}

/// Screencasts over a [`FakeChromium`], with the event loop a browser has.
async fn screencasts(chromium: &FakeChromium) -> Screencasts {
    let (cdp, mut events) = Cdp::connect(&chromium.url).await.unwrap();
    let screencasts = Screencasts::new(Arc::new(cdp));
    let routes = screencasts.clone();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            routes.route(event);
        }
        routes.end_all();
    });
    screencasts
}

async fn next_frame(frames: &mut watch::Receiver<Option<Frame>>) -> Option<u8> {
    let changed = async {
        loop {
            frames.changed().await.ok()?;
            if let Some(frame) = frames.borrow_and_update().clone() {
                return Some(frame.jpeg[0]);
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), changed)
        .await
        .expect("a frame or the end of the stream")
}

#[tokio::test]
async fn viewers_share_one_screencast_that_stops_with_the_last() {
    let mut chromium = FakeChromium::listen().await;
    let casts = screencasts(&chromium).await;

    let mut first = casts.watch("tab");
    chromium.expect("Page.startScreencast").await;
    chromium.frame(1);
    assert_eq!(next_frame(&mut first).await, Some(1));

    // The page is still, so the frame already taken is all there is to show.
    let mut second = casts.watch("tab");
    assert_eq!(next_frame(&mut second).await, Some(1));

    drop(first);
    chromium.frame(2);
    assert_eq!(next_frame(&mut second).await, Some(2));
    drop(second);
    let before = chromium.expect("Target.detachFromTarget").await;
    assert!(
        !before.iter().any(|method| method == "Page.startScreencast"),
        "the second viewer started a screencast of its own: {before:?}"
    );
}

#[tokio::test]
async fn a_slow_viewer_gets_the_newest_frame_and_holds_up_nobody() {
    let mut chromium = FakeChromium::listen().await;
    let casts = screencasts(&chromium).await;
    let mut slow = casts.watch("tab");
    let mut quick = casts.watch("tab");
    chromium.expect("Page.startScreencast").await;

    for number in 1..=5 {
        chromium.frame(number);
        assert_eq!(next_frame(&mut quick).await, Some(number));
        chromium.expect("Page.screencastFrameAck").await;
    }

    assert_eq!(next_frame(&mut slow).await, Some(5));
}

#[tokio::test]
async fn a_frame_that_arrives_after_a_newer_one_is_acknowledged_and_not_shown() {
    let mut chromium = FakeChromium::listen().await;
    let casts = screencasts(&chromium).await;
    let mut viewer = casts.watch("tab");
    chromium.expect("Page.startScreencast").await;
    chromium.frame_taken_at(1, 100.2);
    assert_eq!(next_frame(&mut viewer).await, Some(1));

    chromium.frame_taken_at(2, 100.1);
    chromium.expect("Page.screencastFrameAck").await;
    chromium.expect("Page.screencastFrameAck").await;
    assert!(!viewer.has_changed().unwrap());

    // The clock was set back an hour.
    chromium.frame_taken_at(3, 100.2 - 3600.0);
    assert_eq!(next_frame(&mut viewer).await, Some(3));
}

/// Chromium drops what it draws while two frames are unacknowledged.
#[tokio::test]
async fn a_page_that_moved_is_pictured_once_more_when_it_stops() {
    let mut chromium = FakeChromium::listen().await;
    let casts = screencasts(&chromium).await;
    let _viewer = casts.watch("tab");
    chromium.expect("Page.startScreencast").await;
    chromium.frame(1);
    chromium.frame(2);

    chromium.expect("Page.stopScreencast").await;
    chromium.expect("Page.startScreencast").await;
    chromium.frame(3);
    chromium.expect("Page.screencastFrameAck").await;

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        chromium.commands.try_recv().is_err(),
        "the settling frame started another round"
    );
}

#[tokio::test]
async fn viewers_are_let_go_when_the_tab_closes() {
    let mut chromium = FakeChromium::listen().await;
    let casts = screencasts(&chromium).await;
    let mut viewer = casts.watch("tab");
    chromium.expect("Page.startScreencast").await;

    let detached = json!({
        "method": "Target.detachedFromTarget",
        "params": { "sessionId": "s1", "targetId": "tab" },
    });
    chromium.events.try_send(detached).unwrap();

    assert_eq!(next_frame(&mut viewer).await, None);
}

#[tokio::test]
async fn viewers_are_let_go_when_the_browser_dies() {
    let mut chromium = FakeChromium::listen().await;
    let casts = screencasts(&chromium).await;
    let mut viewer = casts.watch("tab");
    chromium.expect("Page.startScreencast").await;

    drop(chromium);

    assert_eq!(next_frame(&mut viewer).await, None);
}

#[tokio::test]
async fn an_image_without_the_browser_says_so() {
    let browser = SharedBrowser::new(None, 0, CancellationToken::new());

    assert!(matches!(
        browser.endpoint("task-1").await,
        Err(BrowserError::NotInstalled)
    ));
    assert!(matches!(
        browser.watch_tab("task-1", "tab").await,
        Err(BrowserError::TabNotFound)
    ));
    let mut tabs = Box::pin(browser.watch_tabs("task-1".to_string()));
    assert_eq!(tabs.next().await, Some(Vec::new()));
}

#[test]
fn the_browser_is_started_without_the_sandboxes_tokens() {
    let profile = std::path::Path::new("/profile");
    let command = process::command("chromium".as_ref(), 1, profile, "task-1");
    let removed: HashSet<_> = command
        .as_std()
        .get_envs()
        .filter(|(_, value)| value.is_none())
        .map(|(name, _)| name.to_str().unwrap())
        .collect();
    assert_eq!(removed, HashSet::from(process::SANDBOX_TOKENS));
}

#[test]
fn only_the_address_the_cli_is_given_counts_as_started() {
    let answer = |url: &str| {
        let line = format!("DevTools listening on {url}");
        process::listening_url(&line, 29_222).expect("an answer")
    };
    let ours = "ws://127.0.0.1:29222/devtools/browser/1";
    assert_eq!(answer(ours).unwrap(), ours);
    // Chromium's own words, connected to by nobody.
    // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
    assert!(answer("ws://[::1]:29222/devtools/browser/1").is_err());
    assert!(process::listening_url("some other line", 29_222).is_none());
}

#[tokio::test]
#[ignore = "needs the image's Chromium at SHARED_BROWSER_BIN"]
async fn a_real_browser_does_not_start_on_a_port_somebody_holds() {
    let executable = std::env::var_os("SHARED_BROWSER_BIN").expect("SHARED_BROWSER_BIN");
    let held = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = held.local_addr().unwrap().port();
    let browser = SharedBrowser::new(Some(executable.into()), port, CancellationToken::new());

    let answer = browser.endpoint("task-1").await;

    assert!(matches!(answer, Err(BrowserError::Start(_))), "{answer:?}");
}

/// The real browser, end to end. Run it in a sandbox image:
/// `cargo test -p moatless-sandbox --lib browser -- --ignored`.
#[tokio::test]
#[ignore = "needs the image's Chromium at SHARED_BROWSER_BIN"]
async fn a_real_browser_starts_on_demand_and_stops_when_unused() {
    let executable = std::env::var_os("SHARED_BROWSER_BIN").expect("SHARED_BROWSER_BIN");
    let port = 29_333;
    let browser = SharedBrowser::with_idle_after(
        Some(executable.into()),
        port,
        Duration::ZERO,
        CancellationToken::new(),
    );
    let mut tabs = Box::pin(browser.watch_tabs("task-1".to_string()));
    assert_eq!(tabs.next().await, Some(Vec::new()));

    let endpoint = browser.endpoint("task-1").await.expect("it starts");
    assert_eq!(endpoint, format!("http://127.0.0.1:{port}"));
    assert!(matches!(
        browser.endpoint("task-2").await,
        Err(BrowserError::InUse)
    ));

    // A CLI session: a context with a tab in it.
    let url = {
        let running = browser.inner.running.lock().await;
        running
            .as_ref()
            .expect("running")
            .process
            .websocket_url()
            .to_string()
    };
    let (session, _events) = Cdp::connect(&url).await.unwrap();
    let context = session
        .request(
            None,
            "Target.createBrowserContext",
            json!({ "disposeOnDetach": true }),
        )
        .await
        .unwrap();
    session
        .request(
            None,
            "Target.createTarget",
            json!({ "url": "data:text/html,hello", "browserContextId": context["browserContextId"] }),
        )
        .await
        .unwrap();
    let open = loop {
        let open = tabs.next().await.expect("tab list");
        if !open.is_empty() {
            break open;
        }
    };
    let ids: HashSet<_> = open.iter().map(|tab| tab.id.clone()).collect();
    assert_eq!(ids.len(), 1, "the startup page is not a tab: {open:?}");
    assert!(matches!(
        browser.watch_tab("task-2", &open[0].id).await,
        Err(BrowserError::TabNotFound)
    ));
    let mut frames = browser.watch_tab("task-1", &open[0].id).await.unwrap();
    frames.changed().await.expect("a frame of a still page");
    assert_eq!(
        frames.borrow().as_ref().map(|frame| frame.viewport),
        Some((1280, 720))
    );

    // Still in use, whatever the clock says.
    let cdp = {
        let running = browser.inner.running.lock().await;
        Arc::clone(&running.as_ref().expect("running").cdp)
    };
    assert!(!stop_if_idle(&browser.inner, &cdp).await);

    session.close();
    while tabs.next().await.expect("tab list") != Vec::new() {}
    assert_eq!(next_frame(&mut frames).await, None);
    assert!(stop_if_idle(&browser.inner, &cdp).await);
    assert!(browser.inner.running.lock().await.is_none());
}
