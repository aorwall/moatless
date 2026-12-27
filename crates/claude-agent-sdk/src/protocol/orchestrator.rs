use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::api::control::{
    ControlResponseEnvelope, ControlResponseInner, ControlResponsePayload,
    IncomingControlRequestInner, RawStdoutMessage,
};
use crate::api::messages::{PromptState, ResultMessage, SdkMessage};
use crate::api::permissions::{PermissionContext, PermissionHandler, PermissionResult};
use crate::error::{Result, SdkError};
use crate::session_cost::SessionCost;
use crate::transport::{StdinWriter, Transport};

use super::request_tracker::{ControlErrorInfo, RequestTracker};
use super::unread_prompts::UnreadPrompts;

/// How long the CLI gets after a `result` to take a message it still holds. It
/// takes one within milliseconds, so a longer silence means it never will.
const UNREAD_PROMPT_WAIT: Duration = Duration::from_secs(10);

/// How long the CLI gets to report the rest of the messages it takes at once.
const TAKEN_TOGETHER: Duration = Duration::from_millis(250);

/// What the CLI is doing when its stream ends.
enum AtEnd {
    Idle,
    /// It went on to a message it took after a failed `result`.
    Working,
}

/// Spawns a background task that reads from the subprocess transport, routes
/// messages to the consumer channel, and dispatches control requests.
pub(crate) struct Orchestrator;

impl Orchestrator {
    /// Spawn the orchestrator background task.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate handle the read loop owns; a struct would only relocate the arity"
    )]
    pub(crate) fn spawn(
        mut transport: Box<dyn Transport>,
        message_tx: mpsc::Sender<Result<SdkMessage>>,
        request_tracker: Arc<Mutex<RequestTracker>>,
        permission_handler: Option<Arc<dyn PermissionHandler>>,
        stdin_writer: Arc<dyn StdinWriter>,
        cancellation_token: CancellationToken,
        mut session_cost: SessionCost,
        prompt_suggestion_wait: Option<Duration>,
        unread: UnreadPrompts,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let result = Self::run_loop(
                &mut *transport,
                &message_tx,
                &request_tracker,
                permission_handler.as_ref(),
                &stdin_writer,
                &cancellation_token,
                &mut session_cost,
                prompt_suggestion_wait,
                &unread,
            )
            .await;
            session_cost.mark_exiting();

            if let Err(e) = &result {
                if let SdkError::Cancelled = e {
                    debug!("Orchestrator cancelled");
                } else {
                    error!(error = %e, "Orchestrator error");
                    let _ = message_tx
                        .send(Err(SdkError::Internal(e.to_string())))
                        .await;
                }
            }

            {
                let mut tracker = request_tracker.lock().await;
                tracker.cancel_all();
            }

            let shutdown_reason = match &result {
                Ok(_) => "completed",
                Err(SdkError::Cancelled) => "cancelled",
                Err(_) => "error",
            };

            // Left to finish, the CLI would answer a message the caller sends
            // again, or leaves to the retry of a failed turn.
            if unread.close() || matches!(&result, Ok(AtEnd::Working)) {
                transport.kill().await;
            } else {
                transport.close().await;
            }
            // Only now has the CLI written the `cost-state` a resume restores.
            drop(session_cost);

            debug!(reason = shutdown_reason, "Orchestrator shutdown complete");
        })
    }

    /// Route stdout until EOF or the `result`, plus `prompt_suggestion_wait` for
    /// the `prompt_suggestion` after it. A `result` that leaves a message unread
    /// is not the last: see `QueryHandle::send_user_message`.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a separate handle the read loop owns; a struct would only relocate the arity"
    )]
    async fn run_loop(
        transport: &mut dyn Transport,
        message_tx: &mpsc::Sender<Result<SdkMessage>>,
        request_tracker: &Arc<Mutex<RequestTracker>>,
        permission_handler: Option<&Arc<dyn PermissionHandler>>,
        stdin_writer: &Arc<dyn StdinWriter>,
        cancellation_token: &CancellationToken,
        session_cost: &mut SessionCost,
        prompt_suggestion_wait: Option<Duration>,
        unread: &UnreadPrompts,
    ) -> Result<AtEnd> {
        // Set once the `result` is delivered: the instant the stream ends
        // without a suggestion.
        let mut suggestion_deadline: Option<Instant> = None;
        // Set while a `result` waits for the CLI to take an unread message.
        let mut unread_deadline: Option<Instant> = None;
        let mut failed = false;
        loop {
            let msg = tokio::select! {
                result = transport.read_message() => result?,
                () = cancellation_token.cancelled() => {
                    return Err(SdkError::Cancelled);
                }
                () = sleep_until_some(suggestion_deadline) => {
                    debug!("No prompt suggestion before the wait ran out — ending message stream");
                    return Ok(AtEnd::Idle);
                }
                () = sleep_until_some(unread_deadline) => {
                    warn!("The CLI never took a message sent during the turn — ending message stream");
                    return Ok(if failed { AtEnd::Working } else { AtEnd::Idle });
                }
            };

            let Some(msg) = msg else {
                info!("Transport EOF — orchestrator exiting");
                return Ok(AtEnd::Idle);
            };

            match msg {
                RawStdoutMessage::Sdk(sdk_msg) => {
                    let mut sdk_msg = *sdk_msg;
                    let is_suggestion = matches!(&sdk_msg, SdkMessage::PromptSuggestion(_));
                    if suggestion_deadline.is_some() && !is_suggestion {
                        debug!(
                            "Message after the result while awaiting a prompt suggestion — dropped"
                        );
                        continue;
                    }
                    if let SdkMessage::PromptLifecycle(lifecycle) = &sdk_msg {
                        unread.observe(lifecycle);
                        if lifecycle.state == PromptState::Started {
                            unread_deadline = failed.then(|| Instant::now() + TAKEN_TOGETHER);
                        }
                    } else if failed {
                        debug!("Message after a failed result — dropped");
                        continue;
                    }
                    session_cost.observe(&mut sdk_msg);
                    // Decided before the message is forwarded: a send the caller
                    // makes on seeing the `result` must find the stream closed.
                    let is_result = matches!(&sdk_msg, SdkMessage::Result(_));
                    // The CLI takes an unread message after a failure too, too
                    // soon for a kill to prevent. The caller has to hear of it:
                    // sent again, the message would be answered twice.
                    failed |= is_result
                        && !matches!(
                            &sdk_msg,
                            SdkMessage::Result(ResultMessage::Success(success)) if !success.is_error
                        );
                    let awaits_unread = is_result
                        && if failed {
                            unread.close()
                        } else {
                            !unread.close_if_read()
                        };
                    if message_tx.send(Ok(sdk_msg)).await.is_err() {
                        warn!("Consumer dropped — orchestrator exiting");
                        return Ok(AtEnd::Idle);
                    }
                    if is_suggestion && suggestion_deadline.is_some() {
                        return Ok(AtEnd::Idle);
                    }
                    // Taken after a failure, or dropped: nothing to wait for.
                    if unread_deadline.is_some() && unread.close_if_read() {
                        return Ok(if failed { AtEnd::Working } else { AtEnd::Idle });
                    }
                    if awaits_unread {
                        unread_deadline = Some(Instant::now() + UNREAD_PROMPT_WAIT);
                        continue;
                    }
                    if is_result {
                        if let Some(wait) = prompt_suggestion_wait {
                            suggestion_deadline = Some(Instant::now() + wait);
                            continue;
                        }
                        info!("Result message delivered — ending message stream");
                        return Ok(AtEnd::Idle); // Drops message_tx → recv() returns None naturally
                    }
                }
                RawStdoutMessage::IncomingControlRequest {
                    request_id,
                    request,
                } => match request {
                    IncomingControlRequestInner::CanUseTool {
                        tool_name,
                        input,
                        tool_use_id,
                        agent_id,
                        permission_suggestions,
                        blocked_path,
                        decision_reason,
                    } => {
                        // Spawned, not awaited: a decision can take as long as
                        // the person deciding, and awaiting here would stall
                        // the only stdout reader, leaving already-written
                        // messages — including the call being asked about —
                        // unread until answered.
                        let context = PermissionContext {
                            tool_use_id: tool_use_id.clone(),
                            agent_id,
                            suggestions: permission_suggestions,
                            blocked_path,
                            decision_reason,
                        };
                        let permission_handler = permission_handler.cloned();
                        let stdin_writer = Arc::clone(stdin_writer);
                        let cancellation_token = cancellation_token.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                () = Self::answer_can_use_tool(
                                    request_id,
                                    &tool_name,
                                    input,
                                    context,
                                    permission_handler.as_deref(),
                                    &stdin_writer,
                                ) => {}
                                () = cancellation_token.cancelled() => {
                                    debug!(
                                        tool_name = %tool_name,
                                        "Cancelled while a permission decision was outstanding \
                                         — leaving it unanswered"
                                    );
                                }
                            }
                        });
                    }
                    request => {
                        Self::handle_incoming_control_request(request_id, request, stdin_writer)
                            .await;
                    }
                },
                RawStdoutMessage::ControlResponse(response) => {
                    Self::handle_control_response(response, request_tracker).await;
                }
                RawStdoutMessage::ControlCancelRequest { request_id } => {
                    let mut tracker = request_tracker.lock().await;
                    if tracker.is_pending(&request_id) {
                        tracker.resolve_error(
                            &request_id,
                            ControlErrorInfo {
                                error: "Request cancelled by CLI".to_string(),
                            },
                        );
                    }
                }
                RawStdoutMessage::KeepAlive => {
                    debug!("Received keep-alive");
                }
                RawStdoutMessage::Unknown(value) => {
                    debug!(value = %value, "Unknown message type — ignoring");
                }
            }
        }
    }

    /// Put one `can_use_tool` request to the handler and write its answer.
    ///
    /// Runs off the read loop: the handler may take arbitrarily long, including
    /// waiting on a person.
    async fn answer_can_use_tool(
        request_id: String,
        tool_name: &str,
        input: serde_json::Map<String, serde_json::Value>,
        context: PermissionContext,
        permission_handler: Option<&dyn PermissionHandler>,
        stdin_writer: &Arc<dyn StdinWriter>,
    ) {
        let tool_use_id = context.tool_use_id.clone();
        let response = if let Some(handler) = permission_handler {
            match handler.can_use_tool(tool_name, &input, context).await {
                PermissionResult::Allow {
                    updated_input,
                    updated_permissions,
                } => {
                    // CLI's Zod schema requires `updatedInput` to be a record
                    // for `behavior: "allow"` responses. Use the updated input
                    // if provided, otherwise fall back to the original input.
                    let input_value = match updated_input {
                        Some(map) => serde_json::Value::Object(map),
                        None => serde_json::Value::Object(input),
                    };
                    let mut resp = serde_json::json!({
                        "behavior": "allow",
                        "toolUseID": tool_use_id,
                        "updatedInput": input_value,
                    });
                    if let Some(perms) = updated_permissions {
                        resp["updatedPermissions"] =
                            serde_json::to_value(perms).unwrap_or_default();
                    }
                    ControlResponsePayload {
                        subtype: "success".to_string(),
                        request_id,
                        response: Some(resp),
                        error: None,
                    }
                }
                PermissionResult::Deny { message, interrupt } => {
                    let mut resp = serde_json::json!({
                        "behavior": "deny",
                        "message": message,
                        "toolUseID": tool_use_id,
                    });
                    if let Some(interrupt) = interrupt {
                        resp["interrupt"] = serde_json::Value::Bool(interrupt);
                    }
                    ControlResponsePayload {
                        subtype: "success".to_string(),
                        request_id,
                        response: Some(resp),
                        error: None,
                    }
                }
            }
        } else {
            // No permission handler — auto-allow with original input
            ControlResponsePayload {
                subtype: "success".to_string(),
                request_id,
                response: Some(serde_json::json!({
                    "behavior": "allow",
                    "toolUseID": tool_use_id,
                    "updatedInput": serde_json::Value::Object(input),
                })),
                error: None,
            }
        };

        Self::write_control_response(response, stdin_writer).await;
    }

    /// Handle a control request the read loop answers in line, in the order the
    /// CLI asked. `can_use_tool` is not one of them — it is spawned; see
    /// [`Self::answer_can_use_tool`].
    async fn handle_incoming_control_request(
        request_id: String,
        request: IncomingControlRequestInner,
        stdin_writer: &Arc<dyn StdinWriter>,
    ) {
        match request {
            IncomingControlRequestInner::CanUseTool { .. } => {
                warn!("can_use_tool reached the in-line control path — ignoring");
            }
            IncomingControlRequestInner::HookCallback { callback_id, .. } => {
                // The SDK registers no hook callbacks; answer "continue" so a
                // stray one cannot stall the CLI.
                debug!(callback_id = %callback_id, "Hook callback received — auto-responding");
                let response = ControlResponsePayload {
                    subtype: "success".to_string(),
                    request_id,
                    response: Some(serde_json::json!({})),
                    error: None,
                };
                Self::write_control_response(response, stdin_writer).await;
            }
            IncomingControlRequestInner::McpMessage { server_name, .. } => {
                debug!(server_name = %server_name, "MCP message received — no SDK servers registered");
            }
        }
    }

    /// Write a control response envelope to stdin.
    async fn write_control_response(
        response: ControlResponsePayload,
        stdin_writer: &Arc<dyn StdinWriter>,
    ) {
        let envelope = ControlResponseEnvelope {
            msg_type: "control_response".to_string(),
            response,
        };

        if let Ok(json) = serde_json::to_string(&envelope) {
            let _ = stdin_writer.write_json_line(&json).await;
        }
    }

    async fn handle_control_response(
        response: ControlResponseInner,
        request_tracker: &Arc<Mutex<RequestTracker>>,
    ) {
        let mut tracker = request_tracker.lock().await;

        match response {
            ControlResponseInner::Success {
                request_id,
                response,
            } => {
                if !tracker.resolve_success(&request_id, response) {
                    warn!(request_id = %request_id, "Received response for unknown request");
                }
            }
            ControlResponseInner::Error {
                request_id, error, ..
            } => {
                if !tracker.resolve_error(&request_id, ControlErrorInfo { error }) {
                    warn!(request_id = %request_id, "Received error response for unknown request");
                }
            }
        }
    }
}

/// Sleep until `deadline`, or forever when there is none.
async fn sleep_until_some(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
