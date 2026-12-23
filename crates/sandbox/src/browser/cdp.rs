//! A `DevTools` protocol client over the browser's one WebSocket, with
//! per-target sessions multiplexed on it (`flatten`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Either way, a full buffer makes its writer wait: the connection carries tab
/// changes, a few requests and at most two frames per screencast.
const BUFFER: usize = 256;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CdpError {
    #[error("the browser connection is closed")]
    Closed,
    #[error("the browser did not answer {0}")]
    TimedOut(&'static str),
    #[error("the browser refused {method}: {message}")]
    Refused {
        method: &'static str,
        message: String,
    },
    #[error("could not connect to the browser: {0}")]
    Connect(String),
}

/// Something the browser reported on its own.
pub(super) struct Event {
    pub(super) session: Option<String>,
    pub(super) method: String,
    pub(super) params: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Incoming {
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    result: Value,
    error: Option<IncomingError>,
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct IncomingError {
    message: String,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub(super) struct Cdp {
    outgoing: mpsc::Sender<String>,
    pending: Pending,
    next_id: AtomicU64,
    closed: CancellationToken,
}

impl Cdp {
    /// Connect to `url`. The receiver ends when the connection does.
    pub(super) async fn connect(url: &str) -> Result<(Self, mpsc::Receiver<Event>), CdpError> {
        let connecting = tokio_tungstenite::connect_async(url);
        let (socket, _) = tokio::time::timeout(REQUEST_TIMEOUT, connecting)
            .await
            .map_err(|_| CdpError::Connect("timed out".to_string()))?
            .map_err(|error| CdpError::Connect(error.to_string()))?;
        let (mut sink, mut stream) = socket.split();
        let (outgoing, mut to_send) = mpsc::channel::<String>(BUFFER);
        let (event_tx, events) = mpsc::channel(BUFFER);
        let pending = Pending::default();
        let closed = CancellationToken::new();

        let reader_pending = Arc::clone(&pending);
        let connection_closed = closed.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    message = stream.next() => match message {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(event) = receive(&text, &reader_pending)
                                && event_tx.send(event).await.is_err()
                            {
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    },
                    message = to_send.recv() => {
                        let Some(message) = message else { break };
                        if sink.send(Message::text(message)).await.is_err() { break }
                    }
                    () = connection_closed.cancelled() => break,
                }
            }
            connection_closed.cancel();
            // Fails every request still waiting, by dropping its sender.
            lock(&reader_pending).clear();
        });
        let cdp = Self {
            outgoing,
            pending,
            next_id: AtomicU64::new(1),
            closed,
        };
        Ok((cdp, events))
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    pub(super) fn close(&self) {
        self.closed.cancel();
    }

    /// Send `method` and wait for its result. `session` is the target session
    /// it is for, or `None` for the browser itself.
    pub(super) async fn request(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: Value,
    ) -> Result<Value, CdpError> {
        let (reply, answer) = oneshot::channel();
        let id = self.send(session, method, &params, Some(reply)).await?;
        match tokio::time::timeout(REQUEST_TIMEOUT, answer).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(message))) => Err(CdpError::Refused { method, message }),
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(CdpError::TimedOut(method))
            }
        }
    }

    /// Send `method` without waiting for an answer.
    pub(super) async fn notify(&self, session: &str, method: &'static str, params: &Value) {
        // A closed connection ends the event stream, which is where every
        // caller learns of it.
        let _ = self.send(Some(session), method, params, None).await;
    }

    async fn send(
        &self,
        session: Option<&str>,
        method: &'static str,
        params: &Value,
        reply: Option<oneshot::Sender<Result<Value, String>>>,
    ) -> Result<u64, CdpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        if let Some(reply) = reply {
            lock(&self.pending).insert(id, reply);
        }
        // Checked after the insert: the reader clears `pending` once closed, so
        // an entry added later would wait out its whole timeout.
        if self.is_closed() || self.outgoing.send(message.to_string()).await.is_err() {
            lock(&self.pending).remove(&id);
            return Err(CdpError::Closed);
        }
        Ok(id)
    }
}

/// Settle the request `text` answers, or return the event it is.
fn receive(text: &str, pending: &Pending) -> Option<Event> {
    let message = serde_json::from_str::<Incoming>(text).ok()?;
    if let Some(id) = message.id {
        if let Some(reply) = lock(pending).remove(&id) {
            let _ = reply.send(match message.error {
                Some(error) => Err(error.message),
                None => Ok(message.result),
            });
        }
        return None;
    }
    Some(Event {
        session: message.session_id,
        method: message.method?,
        params: message.params,
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
