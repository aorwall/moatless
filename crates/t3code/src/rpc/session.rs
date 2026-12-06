use crate::authentication::viewer_scope;
use crate::oauth::Scope;
use crate::rpc::config::now_rfc3339;
use crate::rpc::envelope::ClientFrame;
use crate::rpc::envelope::RequestId;
use crate::rpc::envelope::connection_defect;
use crate::rpc::envelope::failure_exit;
use crate::rpc::envelope::interrupted_exit;
use crate::rpc::envelope::typed_failure_exit;
use crate::rpc::envelope::valid_request_id;
use crate::rpc::errors::authorization_error;
use crate::rpc::errors::unsupported_exit;
use crate::rpc::metrics::answered;
use crate::rpc::metrics::classify;
use crate::rpc::metrics::request_root_span;
use crate::rpc::outbound::OutboundSender;
use crate::rpc::table::Handler;
use crate::rpc::table::Method;
use crate::rpc::table::MethodTable;
use crate::rpc::table::Request;
use crate::skills;
use crate::skills::WorkspaceSnapshot;
use crate::state::UiRpcState;
use crate::subscription::DetachedSet;
use crate::subscription::StreamSet;
use moatless_types::ui_rpc::UiRpcAuthIdentity;
use serde_json::Value;
use serde_json::json;
use std::future::Future;
use std::future::ready;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;
use tracing::error;
use tracing::warn;

pub(crate) const MAX_MESSAGES_PER_FRAME: usize = 128;
pub(crate) const MAX_ACTIVE_STREAMS: usize = 64;

/// How many entries a workspace search answers with when the client asks for no
/// particular number.
///
/// The picker renders a scrolling list; a hundred is past what anyone reads and
/// well inside what one gRPC round trip returns.
pub(crate) const SEARCH_ENTRIES_LIMIT: usize = 100;

/// The most entries one search may ask for, whatever the client requests.
///
/// The limit reaches the Sandbox, which walks the tree to satisfy it, so an
/// unbounded request is a way to make a pod work arbitrarily hard from a
/// keystroke.
pub(crate) const SEARCH_ENTRIES_MAX: usize = 200;

/// How many conversations one search answers with.
///
/// One row per Task, so this is fifty conversations rather than fifty messages
/// — the palette shows a handful and this leaves room to rank.
pub(crate) const SEARCH_THREADS_LIMIT: i64 = 50;

/// The shortest query worth running against every Message body.
///
/// A one-character search matches most of the corpus and tells the person
/// nothing, costing a full scan to say so; below this the answer is empty
/// without a query.
pub(crate) const SEARCH_THREADS_MIN_QUERY: usize = 2;

/// The most `cwd`s one connection keeps skill listings for.
///
/// Every `cwd` addressed is republished on every provider refresh; past this
/// the oldest is dropped, and the composer asks for it again if the person goes
/// back.
pub(crate) const MAX_WORKSPACE_SNAPSHOTS: usize = 32;

/// The most requests one connection answers off its frame loop at once.
///
/// Past this a request is answered on the loop instead (where every request was
/// answered before any detached); the cap bounds work in flight, and reaching
/// it costs latency, not an answer.
pub(crate) const MAX_DETACHED_REQUESTS: usize = 32;

/// The `subscribeServerConfig` request this connection has open, when it has
/// one.
///
/// A refreshed provider list reaches the client's state through that stream and
/// nowhere else — the reply to `server.refreshProviders` only tells the
/// composer whether to ask again.
#[derive(Clone, Debug, Default)]
pub(crate) struct ConfigStream(Arc<Mutex<Option<RequestId>>>);

impl ConfigStream {
    pub(crate) fn opened(&self) -> Option<RequestId> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn open(&self, id: &RequestId) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(id.clone());
    }

    /// Forget the stream `id` opened. Another id closes nothing: the client
    /// interrupts each of its subscriptions and only one of them is this.
    pub(crate) fn close(&self, id: &RequestId) {
        let mut opened = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if opened.as_ref() == Some(id) {
            *opened = None;
        }
    }
}

/// The per-`cwd` composer listings this connection has resolved, oldest first.
///
/// Kept because a `providerStatuses` event replaces the whole provider list;
/// publishing only the just-asked `cwd` would empty the composer of every
/// thread already opened.
#[derive(Clone, Debug, Default)]
pub(crate) struct WorkspaceSnapshots(Arc<Mutex<Vec<WorkspaceSnapshot>>>);

impl WorkspaceSnapshots {
    /// Record one `cwd`'s listing, replacing what this connection knew of it.
    pub(crate) fn remember(&self, snapshot: WorkspaceSnapshot) {
        let mut snapshots = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        snapshots.retain(|known| known.cwd() != snapshot.cwd());
        snapshots.push(snapshot);
        if snapshots.len() > MAX_WORKSPACE_SNAPSHOTS {
            snapshots.remove(0);
        }
    }

    pub(crate) fn published(&self) -> Vec<WorkspaceSnapshot> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// This connection's id, unique across replicas: a sandbox tells the viewers
/// of one terminal apart by it.
#[derive(Clone, Debug)]
pub(crate) struct ConnectionId(Arc<str>);

impl Default for ConnectionId {
    fn default() -> Self {
        Self(Arc::from(uuid::Uuid::new_v4().to_string()))
    }
}

impl ConnectionId {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The session state a request may reach without holding the connection.
///
/// Both halves are behind a lock so `server.refreshProviders` can be answered
/// off the frame loop; a guard is held for a single read or write, never across
/// an await, and poisoning is recovered rather than propagated.
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedSession {
    pub(crate) config_stream: ConfigStream,
    pub(crate) workspace_snapshots: WorkspaceSnapshots,
    pub(crate) connection_id: ConnectionId,
}

pub(crate) struct ProtocolSession {
    pub(crate) streams: StreamSet,
    /// The requests this connection has running elsewhere: every
    /// [`Handler::Detached`] method's.
    pub(crate) detached: DetachedSet,
    pub(crate) shared: SharedSession,
    /// Set when a [`Handler::Stream`] opens, until the socket has sent the frame
    /// answering it; the socket clears it.
    pub(crate) opened_stream: Arc<AtomicBool>,
    methods: &'static MethodTable,
}

impl ProtocolSession {
    pub(crate) fn new(frames: OutboundSender, methods: &'static MethodTable) -> Self {
        Self {
            streams: StreamSet::new(frames.clone()),
            detached: DetachedSet::new(frames),
            shared: SharedSession::default(),
            opened_stream: Arc::default(),
            methods,
        }
    }

    /// Answer one request, or start it.
    ///
    /// `None`: the method is [`Handler::Detached`], so it answers on the frame
    /// channel once it finishes.
    async fn answer(
        &mut self,
        id: RequestId,
        tag: String,
        payload: Value,
        state: &UiRpcState,
        identity: &UiRpcAuthIdentity,
        span: &tracing::Span,
    ) -> Option<Vec<Value>> {
        // Copied out so a borrow of an entry is not a borrow of `self`, which a
        // stream handler takes.
        let methods = self.methods;
        let method = methods.get(&tag);
        let label = method.map(|method| method.tag);
        if let Some(refusal) = self.refuse(&id, &tag, method, identity) {
            return Some(answered(span, label, identity, ready(refusal)).await);
        }
        let Some((method, handler)) =
            method.and_then(|method| method.handler().map(|handler| (method, handler)))
        else {
            let unsupported = vec![unsupported_exit(&id, &tag)];
            return Some(answered(span, label, identity, ready(unsupported)).await);
        };
        let request = Request {
            id: id.clone(),
            tag: method.tag,
            scope: method.scope,
            payload,
            state: state.clone(),
            identity: identity.clone(),
            shared: self.shared.clone(),
        };
        match handler {
            Handler::Detached(respond) => {
                let request = respond(request);
                let detached = {
                    let span = span.clone();
                    let identity = identity.clone();
                    async move { answered(&span, label, &identity, request).await }
                };
                match self.detached.spawn(&id, detached) {
                    None => None,
                    // At the cap: answered on the frame loop, which is where
                    // every request was answered before any of them detached.
                    Some(request) => Some(request.await),
                }
            }
            Handler::Session(respond) => {
                let answer = respond(request);
                let answering = {
                    let span = span.clone();
                    let identity = identity.clone();
                    async move { answered(&span, label, &identity, answer).await }
                };
                Some(to_completion(&id, label, identity, answering).await)
            }
            Handler::Stream(open) => {
                self.opened_stream.store(true, Ordering::SeqCst);
                Some(answered(span, label, identity, open(self, request)).await)
            }
        }
    }

    /// The refusals that precede a dispatch, and so precede the choice of which
    /// path answers it.
    fn refuse(
        &mut self,
        id: &RequestId,
        tag: &str,
        method: Option<&Method>,
        identity: &UiRpcAuthIdentity,
    ) -> Option<Vec<Value>> {
        if !valid_request_id(id.as_str()) {
            return Some(vec![connection_defect(
                "invalid_request_id",
                "Request id is not a decimal string and cannot be correlated",
            )]);
        }
        if self.streams.contains_active(id) || self.detached.contains_active(id) {
            return Some(vec![connection_defect(
                "duplicate_request_id",
                format!("Duplicate in-flight RPC request id: {id}"),
            )]);
        }

        // An unknown tag gets the reference server's default for an
        // unclassified method, the narrowest scope this deployment grants. The
        // grant is the deployment's, not the client's: a pairing that asked for
        // less still gets a credential carrying all of it.
        let required = method.map_or(Scope::OrchestrationRead, |method| method.scope);
        if !required.is_granted() {
            // `warn!`, not `debug!`: deployments run at `RUST_LOG=info`, and a
            // client asking for a method this deployment withholds is the
            // refusal an operator most needs to see.
            warn!(%tag, %required, user_id = %identity.user_id, "T3 UI request refused; scope not granted");
            return Some(vec![typed_failure_exit(
                id,
                authorization_error(required, format!("This server does not grant {required}.")),
            )]);
        }
        None
    }
}

/// Run a transition to its end on its own task, and answer with its frames.
///
/// A transition is a write the person already asked for, so dropping this
/// future (its connection closed) deliberately leaves it running rather than
/// cancelling it mid-transaction with nothing logged; its answer is logged as
/// undelivered instead.
async fn to_completion(
    id: &RequestId,
    method: Option<&'static str>,
    identity: &UiRpcAuthIdentity,
    answering: impl Future<Output = Vec<Value>> + Send + 'static,
) -> Vec<Value> {
    let (deliver, delivered) = oneshot::channel();
    let user_id = identity.user_id;
    let request_id = id.as_str().to_string();
    tokio::spawn(async move {
        let frames = answering.await;
        if let Err(frames) = deliver.send(frames) {
            warn!(
                tag = method.unwrap_or("(unknown)"),
                request_id,
                %user_id,
                outcome = classify(&frames).as_str(),
                "T3 UI request finished after its connection closed; its answer was not delivered"
            );
        }
    });
    delivered.await.unwrap_or_else(|_| {
        // The sender is dropped unsent only when the task panicked or the
        // runtime is shutting down.
        error!(
            tag = method.unwrap_or("(unknown)"),
            request_id = id.as_str(),
            %user_id,
            "T3 UI request ended before it answered: it panicked or the server is shutting down"
        );
        vec![failure_exit(id, "The request stopped before it answered.")]
    })
}

#[derive(Debug, Default)]
pub(crate) struct ProtocolOutput {
    pub(crate) frames: Vec<Value>,
    pub(crate) eof: bool,
}

impl ProtocolSession {
    pub(crate) async fn handle_json(
        &mut self,
        bytes: &[u8],
        state: &UiRpcState,
        identity: &UiRpcAuthIdentity,
    ) -> ProtocolOutput {
        // The frame is in this connection's hands from here, so this is where a
        // request batched behind another starts waiting. See `queued_ms` below.
        let received = std::time::Instant::now();
        let value: Value = match serde_json::from_slice(bytes) {
            Ok(value) => value,
            Err(error) => {
                return ProtocolOutput {
                    frames: vec![connection_defect(
                        "malformed_json",
                        format!("Malformed JSON frame: {error}"),
                    )],
                    eof: false,
                };
            }
        };

        let values = match value {
            Value::Array(values) => values,
            value => vec![value],
        };
        if values.len() > MAX_MESSAGES_PER_FRAME {
            return ProtocolOutput {
                frames: vec![connection_defect(
                    "frame_too_large",
                    format!("A frame may contain at most {MAX_MESSAGES_PER_FRAME} messages"),
                )],
                eof: true,
            };
        }

        let mut output = ProtocolOutput::default();
        for value in values {
            let frame: ClientFrame = match serde_json::from_value(value) {
                Ok(frame) => frame,
                Err(error) => {
                    output.frames.push(connection_defect(
                        "malformed_envelope",
                        format!("Malformed RPC envelope: {error}"),
                    ));
                    continue;
                }
            };

            match frame {
                ClientFrame::Ping => output.frames.push(json!({ "_tag": "Pong" })),
                ClientFrame::Eof => {
                    output.eof = true;
                    break;
                }
                ClientFrame::Ack { request_id } => {
                    if !valid_request_id(request_id.as_str()) {
                        output.frames.push(connection_defect(
                            "invalid_ack_id",
                            "Ack requestId is not a decimal string",
                        ));
                        continue;
                    }
                    self.streams.ack(&request_id);
                }
                ClientFrame::Interrupt { request_id } => {
                    if !valid_request_id(request_id.as_str()) {
                        output.frames.push(connection_defect(
                            "invalid_interrupt_id",
                            "Interrupt requestId is not a decimal string",
                        ));
                        continue;
                    }
                    self.streams.interrupt(&request_id);
                    self.detached.interrupt(&request_id);
                    self.shared.config_stream.close(&request_id);
                    output.frames.push(interrupted_exit(&request_id));
                }
                ClientFrame::Request {
                    id,
                    tag,
                    payload,
                    headers,
                    trace_id,
                    span_id,
                    sampled,
                } => {
                    // Not consumed: the sibling diagnostics spec, not this one.
                    drop(headers);
                    let span =
                        request_root_span(&tag, trace_id.as_deref(), span_id.as_deref(), sampled);
                    // What this request waited for behind its own batch. The
                    // wait a *frame* spends behind another frame is not visible
                    // here — see [`crate::rpc::metrics::CONNECTION_BLOCKED`].
                    span.record("queued_ms", received.elapsed().as_secs_f64() * 1000.0);
                    if let Some(frames) =
                        self.answer(id, tag, payload, state, identity, &span).await
                    {
                        output.frames.extend(frames);
                    }
                }
            }
        }
        output
    }
}
/// Read the skills of the Workspace a `cwd` names, and the commands its
/// sessions reported, and record them for this connection.
///
/// A `cwd` this surface never issued, or one whose Workspace this viewer can't
/// be shown, records nothing — the composer falls back to the provider's own
/// lists.
pub(crate) async fn resolve_workspace_skills(
    state: &UiRpcState,
    identity: &UiRpcAuthIdentity,
    cwd: &str,
    snapshots: &WorkspaceSnapshots,
) {
    let viewer = viewer_scope(identity);
    let Some(workspace_id) = skills::workspace_of(state.reads.conversations(), &viewer, cwd).await
    else {
        return;
    };
    let listed = state
        .skills
        .list_for_workspace(&viewer, identity.user_id, &workspace_id)
        .await;
    let task_id = crate::nominal_path::task_id_from_cwd(cwd);
    let slash_commands = state
        .skills
        .slash_commands(&viewer, &workspace_id, task_id)
        .await;
    snapshots.remember(WorkspaceSnapshot::new(
        cwd,
        &now_rfc3339(),
        &listed,
        slash_commands,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixtures::viewer;
    use std::time::Duration;

    #[tokio::test]
    async fn a_transition_runs_to_its_end_after_its_connection_drops() {
        let (release, released) = oneshot::channel::<()>();
        let (finish, finished) = oneshot::channel::<()>();
        let answering = async move {
            released.await.unwrap();
            finish.send(()).unwrap();
            Vec::new()
        };
        let id: RequestId = serde_json::from_value(json!("1")).unwrap();
        let identity = viewer();

        let waiting = to_completion(
            &id,
            Some("orchestration.dispatchCommand"),
            &identity,
            answering,
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), waiting)
                .await
                .is_err(),
            "the request answered before it was released"
        );
        release.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(5), finished)
            .await
            .expect("the dropped request ran to its end")
            .unwrap();
    }

    #[tokio::test]
    async fn a_transition_answers_with_its_frames() {
        let id: RequestId = serde_json::from_value(json!("2")).unwrap();
        let frames =
            to_completion(&id, None, &viewer(), async { vec![json!({"done": true})] }).await;
        assert_eq!(frames, vec![json!({"done": true})]);
    }
}
