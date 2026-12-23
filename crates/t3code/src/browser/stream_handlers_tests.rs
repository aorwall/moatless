use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::routing::get;
use futures::SinkExt;
use moatless_ports::task::MockTaskReader;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::*;
use crate::browser::fake_sandbox::{FakeSandbox, frame};
use crate::tests::fixtures::{state, viewer};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The route over one Sandbox, for a Task named `"task"` that everybody may
/// read until `readable` is cleared.
struct Route {
    sandbox: Arc<FakeSandbox>,
    readable: Arc<AtomicBool>,
    address: std::net::SocketAddr,
}

async fn route(sealed: bool) -> Route {
    let sandbox = FakeSandbox::start().await;
    let readable = Arc::new(AtomicBool::new(true));
    let mut tasks = MockTaskReader::new();
    tasks.expect_readable_sealed().returning({
        let readable = readable.clone();
        move |task_id, _| {
            let found = task_id == "task" && readable.load(Ordering::SeqCst);
            Ok(found.then_some(sealed))
        }
    });
    let mut state = state();
    state.sandboxes = sandbox.clone();
    state.preview.tasks = Arc::new(tasks);
    let router = Router::new()
        .route(ROUTE, get(upgrade))
        .layer(Extension(viewer()))
        .layer(Extension(UiRpcAuthMethod::WebSocketTicket))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Route {
        sandbox,
        readable,
        address,
    }
}

impl Route {
    async fn try_open(&self, query: &str) -> Result<Socket, tungstenite::Error> {
        let url = format!("ws://127.0.0.1:{}{ROUTE}?{query}", self.address.port());
        connect_async(url.into_client_request().unwrap())
            .await
            .map(|(socket, _)| socket)
    }

    /// A viewer of tab `"tab"`, past the two events every stream begins with.
    async fn open(&self) -> Socket {
        let mut socket = self.try_open("threadId=task&tabId=tab").await.unwrap();
        event(&mut socket).await;
        event(&mut socket).await;
        socket
    }

    async fn refused(&self, query: &str) -> u16 {
        match self.try_open(query).await {
            Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
            other => panic!("not refused: {other:?}"),
        }
    }
}

async fn message(socket: &mut Socket) -> tungstenite::Message {
    loop {
        let message = timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("a message")
            .unwrap()
            .unwrap();
        if !matches!(message, tungstenite::Message::Ping(_)) {
            return message;
        }
    }
}

async fn event(socket: &mut Socket) -> Value {
    serde_json::from_str(message(socket).await.to_text().unwrap()).unwrap()
}

async fn say(socket: &mut Socket, message: Value) {
    socket
        .send(tungstenite::Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

/// The next frame, everything before it acknowledged and it not.
async fn next_frame(socket: &mut Socket) -> String {
    loop {
        match message(socket).await {
            tungstenite::Message::Binary(bytes) if !bytes.is_empty() => {
                return String::from_utf8(bytes.to_vec()).unwrap();
            }
            tungstenite::Message::Binary(_) => say(socket, json!({ "type": "ack" })).await,
            _ => {}
        }
    }
}

async fn close_code(socket: &mut Socket) -> u16 {
    loop {
        if let tungstenite::Message::Close(frame) = message(socket).await {
            return frame.unwrap().code.into();
        }
    }
}

#[tokio::test]
async fn a_viewer_is_told_it_may_only_watch_then_sees_the_tab() {
    let route = route(false).await;
    route.sandbox.frames.send_replace(Some(frame("one")));
    let mut socket = route
        .try_open("threadId=task&tabId=tab&maxWidth=640&maxHeight=360")
        .await
        .unwrap();

    assert_eq!(event(&mut socket).await["type"], "frameCapSupported");
    let control = event(&mut socket).await;
    assert_eq!(control["type"], "control");
    assert_eq!(control["canOperate"], false);
    assert_eq!(
        event(&mut socket).await,
        json!({ "type": "viewport", "width": 1280, "height": 720 })
    );
    assert_eq!(next_frame(&mut socket).await, "one");
}

/// The server is what refuses: a client that sends input anyway reaches
/// nothing, whatever it asks for.
#[tokio::test]
async fn nothing_a_viewer_sends_reaches_the_sandbox() {
    let route = route(false).await;
    route.sandbox.frames.send_replace(Some(frame("one")));
    let mut socket = route.open().await;
    for kind in [
        "takeControl",
        "releaseControl",
        "dialog",
        "viewport",
        "mouse",
        "wheel",
        "key",
        "text",
        "resize",
        "navigate",
        "history",
        "reload",
        "stopLoading",
        "probe",
        "selectMenu",
    ] {
        say(
            &mut socket,
            json!({ "type": kind, "url": "https://x.example", "x": 1, "y": 1 }),
        )
        .await;
        assert_eq!(
            from_viewer(&Message::Text(json!({ "type": kind }).to_string().into())),
            FromViewer::Other
        );
    }
    socket
        .send(tungstenite::Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();

    assert_eq!(next_frame(&mut socket).await, "one");
    say(&mut socket, json!({ "type": "ack" })).await;
    route.sandbox.frames.send_replace(Some(frame("two")));
    assert_eq!(next_frame(&mut socket).await, "two");
    assert_eq!(*route.sandbox.calls.lock().unwrap(), ["AttachBrowserTab"]);
}

#[tokio::test]
async fn a_viewer_who_may_not_watch_is_refused_before_the_upgrade() {
    let sealed = route(true).await;
    assert_eq!(sealed.refused("threadId=task&tabId=tab").await, 403);
    let open = route(false).await;
    assert_eq!(open.refused("threadId=other&tabId=tab").await, 404);
    open.readable.store(false, Ordering::SeqCst);
    assert_eq!(open.refused("threadId=task&tabId=tab").await, 404);
    for route in [sealed, open] {
        assert_eq!(*route.sandbox.calls.lock().unwrap(), [""; 0]);
    }
}

#[tokio::test]
async fn losing_access_ends_an_open_stream() {
    let route = route(false).await;
    route.sandbox.frames.send_replace(Some(frame("one")));
    let mut socket = route.open().await;
    next_frame(&mut socket).await;

    route.readable.store(false, Ordering::SeqCst);
    // Idle time passes at once, so the recheck comes without the wait.
    tokio::time::pause();
    let closed = loop {
        if let tungstenite::Message::Close(frame) = socket.next().await.unwrap().unwrap() {
            break frame.unwrap();
        }
    };
    assert_eq!(u16::from(closed.code), CLOSE_NO_ACCESS);
}

#[tokio::test]
async fn a_closed_tab_and_an_old_sandbox_are_told_apart() {
    let route = route(false).await;
    let mut socket = route.try_open("threadId=task&tabId=closed").await.unwrap();
    assert_eq!(close_code(&mut socket).await, CLOSE_TAB_GONE);

    let old = classify_grpc_error(tonic::Status::unimplemented(""), "watch a browser tab");
    assert!(matches!(End::from(old), End::Unavailable(OLD_SANDBOX)));
}

/// A viewer that never acknowledges is sent one frame, holds up nobody, and
/// gets the newest once it does.
#[tokio::test]
async fn a_slow_viewer_skips_frames_and_another_sees_them_all() {
    let route = route(false).await;
    route.sandbox.frames.send_replace(Some(frame("0")));
    let (mut slow, mut quick) = (route.open().await, route.open().await);
    assert_eq!(next_frame(&mut slow).await, "0");
    assert_eq!(next_frame(&mut quick).await, "0");

    for count in 1..=20 {
        say(&mut quick, json!({ "type": "ack" })).await;
        route
            .sandbox
            .frames
            .send_replace(Some(frame(count.to_string())));
        assert_eq!(next_frame(&mut quick).await, count.to_string());
    }
    let sent_to_slow = timeout(Duration::from_secs(5), async {
        for sent in 1.. {
            say(&mut slow, json!({ "type": "ack" })).await;
            if next_frame(&mut slow).await == "20" {
                return sent;
            }
        }
        unreachable!("an endless range")
    })
    .await
    .expect("the newest frame");
    assert!(sent_to_slow < 20, "it was sent every frame it had missed");
}

#[tokio::test]
async fn a_paused_viewer_costs_the_sandbox_nothing() {
    let route = route(false).await;
    route.sandbox.frames.send_replace(Some(frame("one")));
    let mut socket = route
        .try_open("threadId=task&tabId=tab&paused=true")
        .await
        .unwrap();
    event(&mut socket).await;
    event(&mut socket).await;
    assert_eq!(route.sandbox.attaches(), 0);

    say(&mut socket, json!({ "type": "resume" })).await;
    assert_eq!(next_frame(&mut socket).await, "one");
    say(&mut socket, json!({ "type": "pause" })).await;
    timeout(Duration::from_secs(5), route.sandbox.frames.closed())
        .await
        .expect("the Sandbox's stream ended");
}
