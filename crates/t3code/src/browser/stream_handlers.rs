//! `/api/preview-stream/ws`: one tab of the agent's browser, live, in T3
//! Code's preview-stream protocol (its
//! `packages/client-runtime/src/preview/serverBrowserStream.ts`).
//!
//! Binary messages are JPEG frames, or empty ones that time the link, and the
//! viewer acknowledges each. Of the protocol's viewer messages only the ones
//! in [`FromViewer`] do anything here.

use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use sandbox_proto::BrowserFrame;
use sandbox_proto::client::classify_grpc_error;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{interval_at, timeout};
use tracing::{debug, warn};

use super::frame_window::FrameWindow;
use crate::authentication::viewer_scope;
use crate::handlers::{origin_allowed, origin_checked};
use crate::preview::{PreviewError, watchable};
use crate::state::UiRpcState;
use moatless_ports::sandbox::SandboxError;
use moatless_types::access_control::ScopeContext;
use moatless_types::ui_rpc::{UiRpcAuthIdentity, UiRpcAuthMethod};

pub(crate) const ROUTE: &str = "/api/preview-stream/ws";

/// How often an open stream checks that its viewer may still watch.
const RECHECK_INTERVAL: Duration = Duration::from_secs(10);
/// A viewer unheard from this long is gone. Each recheck pings it.
const SILENT_AFTER: Duration = Duration::from_secs(35);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// A viewer sends only small control messages.
const MAX_INBOUND_BYTES: usize = 16 * 1024;

/// The client's close codes; any other makes it connect again. This one makes
/// it ask for access, which is refused before the upgrade.
const CLOSE_NO_ACCESS: u16 = 1008;
const CLOSE_TRY_AGAIN: u16 = 1013;
const CLOSE_TAB_GONE: u16 = 4404;
/// Shown with the message of the `unavailable` event sent before it.
const CLOSE_UNAVAILABLE: u16 = 4500;

const OLD_SANDBOX: &str = "This task's sandbox was started before its browser could be watched. \
     Restart the sandbox to watch it.";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StreamQuery {
    thread_id: String,
    tab_id: String,
    #[serde(default)]
    paused: bool,
}

/// What a viewer may say. Input, navigation, taking control, viewport and
/// dialog answers all land in `Other`, which is dropped.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum FromViewer {
    Ack,
    Pause,
    Resume,
    #[serde(other)]
    Other,
}

pub(crate) async fn upgrade(
    State(state): State<UiRpcState>,
    Extension(identity): Extension<UiRpcAuthIdentity>,
    method: Option<Extension<UiRpcAuthMethod>>,
    headers: HeaderMap,
    Query(query): Query<StreamQuery>,
    websocket: WebSocketUpgrade,
) -> Response {
    if origin_checked(method) && !origin_allowed(&headers, &state.rpc.allowed_origins) {
        warn!(user_id = %identity.user_id, "Rejected a browser stream's origin");
        return refusal(StatusCode::FORBIDDEN, "WebSocket origin is not allowed");
    }
    let viewer = viewer_scope(&identity);
    match watchable(&state.preview, &viewer, &query.thread_id).await {
        Ok(true) => {}
        Ok(false) => {
            return refusal(
                StatusCode::FORBIDDEN,
                "A sealed task's browser cannot be watched",
            );
        }
        Err(PreviewError::NotFound) => {
            return refusal(StatusCode::NOT_FOUND, "Conversation not found");
        }
        Err(error) => {
            warn!(%error, task_id = %query.thread_id, "Could not authorize a browser stream");
            return refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "The task could not be read",
            );
        }
    }
    let watching = Watching {
        state,
        viewer,
        query,
    };
    websocket
        .max_message_size(MAX_INBOUND_BYTES)
        .on_upgrade(move |socket| watching.serve(socket))
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

/// Why a stream ends.
#[derive(Debug)]
enum End {
    /// The socket is closed, broken or silent.
    Disconnected,
    NoAccess,
    TabGone,
    TryAgain,
    Unavailable(&'static str),
}

impl From<SandboxError> for End {
    fn from(error: SandboxError) -> Self {
        match error {
            SandboxError::NotFound(_) => Self::TabGone,
            SandboxError::Unsupported { .. } => Self::Unavailable(OLD_SANDBOX),
            error => {
                debug!(%error, "A browser stream could not be read");
                Self::TryAgain
            }
        }
    }
}

struct Watching {
    state: UiRpcState,
    viewer: ScopeContext,
    query: StreamQuery,
}

type Frames = tonic::Streaming<BrowserFrame>;

impl Watching {
    async fn serve(self, mut socket: WebSocket) {
        let end = match self.stream(&mut socket).await {
            Ok(never) => match never {},
            Err(end) => end,
        };
        debug!(task_id = %self.query.thread_id, ?end, "A browser stream ended");
        let (code, reason) = match end {
            End::Disconnected => return,
            End::NoAccess => (CLOSE_NO_ACCESS, "You can no longer watch this browser"),
            End::TabGone => (CLOSE_TAB_GONE, "The tab is closed"),
            End::TryAgain => (CLOSE_TRY_AGAIN, "The sandbox could not be reached"),
            End::Unavailable(message) => {
                let event = json!({ "type": "unavailable", "message": message });
                if send_event(&mut socket, event).await.is_err() {
                    return;
                }
                (CLOSE_UNAVAILABLE, "The browser cannot be watched")
            }
        };
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        // reason: the stream is over either way; a viewer that is gone needs no
        // close code.
        drop(send(&mut socket, Message::Close(Some(frame))).await);
    }

    async fn stream(&self, socket: &mut WebSocket) -> Result<std::convert::Infallible, End> {
        // Without it the client reconnects at each resize of its panel. The
        // cap itself is ignored: every viewer shares one screencast.
        send_event(socket, json!({ "type": "frameCapSupported" })).await?;
        send_event(
            socket,
            json!({
                "type": "control",
                "canOperate": false,
                "controller": "agent",
                "generation": 0,
                "dialog": null,
            }),
        )
        .await?;

        let mut window = FrameWindow::default();
        // A paused viewer holds no frames, which lets the screencast stop.
        let mut frames = if self.query.paused {
            None
        } else {
            Some(self.attach().await?)
        };
        // Newest wins: a frame the viewer has no room for is replaced.
        let mut waiting: Option<BrowserFrame> = None;
        let mut viewport = (0, 0);
        let mut heard = Instant::now();
        let mut recheck = interval_at(
            tokio::time::Instant::now() + RECHECK_INTERVAL,
            RECHECK_INTERVAL,
        );
        loop {
            if window.can_send(Instant::now())
                && let Some(frame) = waiting.take()
            {
                let size = (frame.viewport_width, frame.viewport_height);
                if size != viewport {
                    let (width, height) = size;
                    let event = json!({ "type": "viewport", "width": width, "height": height });
                    send_event(socket, event).await?;
                    viewport = size;
                }
                if window.idle() {
                    window.probed(Instant::now());
                    send(socket, Message::Binary(Bytes::new())).await?;
                }
                window.sent(Instant::now());
                send(socket, Message::Binary(frame.jpeg)).await?;
            }
            tokio::select! {
                message = socket.recv() => {
                    let message = message.and_then(Result::ok).ok_or(End::Disconnected)?;
                    heard = Instant::now();
                    match from_viewer(&message) {
                        FromViewer::Ack => window.acked(heard),
                        FromViewer::Pause => (frames, waiting) = (None, None),
                        FromViewer::Resume if frames.is_none() => {
                            frames = Some(self.attach().await?);
                        }
                        FromViewer::Resume | FromViewer::Other => {}
                    }
                }
                frame = next(&mut frames) => waiting = Some(frame?),
                _ = recheck.tick() => {
                    if heard.elapsed() > SILENT_AFTER {
                        return Err(End::Disconnected);
                    }
                    self.recheck().await?;
                    send(socket, Message::Ping(Bytes::new())).await?;
                }
            }
        }
    }

    async fn attach(&self) -> Result<Frames, End> {
        let StreamQuery {
            thread_id, tab_id, ..
        } = &self.query;
        let client = match self.state.sandboxes.sandbox_client(thread_id).await {
            Ok(client) => client,
            // A tab does not outlive its Sandbox.
            Err(SandboxError::NotFound(_) | SandboxError::NotReady(_)) => {
                return Err(End::TabGone);
            }
            Err(error) => return Err(error.into()),
        };
        client
            .attach_browser_tab(thread_id.clone(), tab_id.clone())
            .await
            .map_err(broken)
    }

    /// **Failure policy:** a check that could not be made ends nothing; the
    /// next one is made in [`RECHECK_INTERVAL`].
    async fn recheck(&self) -> Result<(), End> {
        match watchable(&self.state.preview, &self.viewer, &self.query.thread_id).await {
            Ok(true) => Ok(()),
            Ok(false) | Err(PreviewError::NotFound) => Err(End::NoAccess),
            Err(error) => {
                warn!(%error, task_id = %self.query.thread_id, "A browser stream's recheck failed");
                Ok(())
            }
        }
    }
}

fn from_viewer(message: &Message) -> FromViewer {
    let Message::Text(text) = message else {
        return FromViewer::Other;
    };
    serde_json::from_str(text).unwrap_or(FromViewer::Other)
}

/// The tab's next frame; never, while the viewer is paused.
async fn next(frames: &mut Option<Frames>) -> Result<BrowserFrame, End> {
    match frames {
        Some(frames) => match frames.next().await {
            Some(frame) => frame.map_err(broken),
            None => Err(End::TabGone),
        },
        None => std::future::pending().await,
    }
}

fn broken(status: tonic::Status) -> End {
    classify_grpc_error(status, "watch a browser tab").into()
}

async fn send_event(socket: &mut WebSocket, event: Value) -> Result<(), End> {
    send(socket, Message::Text(event.to_string().into())).await
}

async fn send(socket: &mut WebSocket, message: Message) -> Result<(), End> {
    match timeout(WRITE_TIMEOUT, socket.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) | Err(_) => Err(End::Disconnected),
    }
}

#[cfg(test)]
#[path = "stream_handlers_tests.rs"]
mod tests;
