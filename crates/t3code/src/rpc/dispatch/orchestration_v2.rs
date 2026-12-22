//! The orchestration V2 methods that read and command one thread.
//!
//! Every read is built from [`thread_detail_v2`], and every write is
//! translated to a [`commands::dispatch`] command; nothing here reads or
//! writes state of its own.

use crate::authentication::viewer_scope;
use crate::commands;
use crate::commands::CommandContext;
use crate::oauth::Scope;
use crate::projection::Compactions;
use crate::projection::ThreadBaseline;
use crate::projection::bound_projection;
use crate::projection::turn_number_of_run;
use crate::reads::T3Reads;
use crate::rpc::envelope::RequestId;
use crate::rpc::envelope::failure_exit;
use crate::rpc::envelope::success_exit;
use crate::rpc::envelope::typed_failure_exit;
use crate::rpc::session::ProtocolSession;
use crate::rpc::table::MethodTable;
use crate::rpc::table::Request;
use crate::rpc::watch;
use crate::snapshots::SnapshotShape;
use crate::snapshots::ThreadDetailV2;
use crate::snapshots::snapshot_sequence;
use crate::snapshots::thread_detail_v2;
use crate::state::UiRpcState;
use crate::subscriptions::OrchestrationV2SubscribeThreadInput;
use moatless_tasks::task::service::ForceStop;
use moatless_types::ui_rpc::UiRpcAuthIdentity;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tracing::error;
use tracing::warn;
use uuid::Uuid;

/// The thread's reads and the command path.
pub(super) fn orchestration_v2_methods() -> MethodTable {
    MethodTable::new()
        .session(
            "orchestration.dispatchCommand",
            Scope::OrchestrationOperate,
            orchestration_dispatch_command_v2,
        )
        .detached(
            "orchestration.getThreadProjection",
            Scope::OrchestrationRead,
            orchestration_get_thread_projection,
        )
        .detached(
            "orchestration.getTurnItem",
            Scope::OrchestrationRead,
            orchestration_get_turn_item,
        )
        .detached(
            "orchestration.forceStopThread",
            Scope::OrchestrationOperate,
            orchestration_force_stop_thread,
        )
        .session(
            "orchestration.launchThread",
            Scope::OrchestrationOperate,
            orchestration_launch_thread,
        )
        .stream(
            "orchestration.subscribeThread",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.orchestration_subscribe_thread_v2(request)),
        )
}

pub(super) fn command_context<'a>(
    state: &'a UiRpcState,
    identity: &UiRpcAuthIdentity,
) -> CommandContext<'a> {
    CommandContext {
        conversations: state.reads.conversations(),
        agents: state.agents.as_ref(),
        sink: state.commands.as_ref(),
        settle_scripts: state.settle_scripts.clone(),
        skills: state.skills.as_ref(),
        sandboxes: state.sandboxes.as_ref(),
        caller: identity.user_id,
    }
}

/// The contract's `OrchestrationV2ThreadLaunchInput`, all optional so that a
/// missing field gets the typed `OrchestrationV2ThreadLaunchError` from
/// `commands::dispatch` rather than a decode Die.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestrationV2ThreadLaunchInput {
    command_id: Option<Value>,
    thread_id: Option<String>,
    reuse_existing_thread: Option<bool>,
    project_id: Option<Value>,
    model_selection: Option<Value>,
    interaction_mode: Option<Value>,
    runtime_mode: Option<Value>,
    workspace_strategy: Option<OrchestrationV2ThreadLaunchWorkspaceStrategy>,
    initial_message: Option<OrchestrationV2ThreadLaunchInitialMessage>,
    /// The `ThreadGroup` a new thread starts in, passed on unread.
    group: Option<Value>,
}

/// The contract's `OrchestrationV2ThreadLaunchWorkspaceStrategy`, of which
/// only `branch` is read: a Task's checkout lives in its Sandbox.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct OrchestrationV2ThreadLaunchWorkspaceStrategy {
    branch: Option<Value>,
}

/// The contract's `OrchestrationV2ThreadLaunchInput.initialMessage`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestrationV2ThreadLaunchInitialMessage {
    message_id: Option<String>,
    text: Option<Value>,
    context: Option<Value>,
    attachments: Option<Value>,
}

/// The contract's `OrchestrationV2ForceStopThreadInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrchestrationV2ForceStopThreadInput {
    thread_id: String,
    run_id: Option<String>,
}

/// The contract's `OrchestrationV2GetThreadProjectionInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrchestrationV2GetThreadProjectionInput {
    thread_id: String,
}

/// The contract's `OrchestrationV2GetTurnItemInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OrchestrationV2GetTurnItemInput {
    thread_id: String,
    item_id: Option<String>,
}

/// `orchestration.dispatchCommand` for a V2 client. Refusals are the
/// contract's `OrchestrationV2DispatchCommandError`, which the composer renders;
/// the payload stays a `Value` so a malformed command gets one, not a Die.
pub(super) async fn orchestration_dispatch_command_v2(request: Request<Value>) -> Vec<Value> {
    let Request {
        id,
        tag,
        payload,
        state,
        identity,
        ..
    } = request;
    let ctx = command_context(&state, &identity);
    match crate::v2_commands::dispatch(&ctx, &viewer_scope(&identity), &payload).await {
        Ok(result) => vec![success_exit(&id, result)],
        Err(refusal) => {
            let command = payload
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            warn!(
                %tag,
                user_id = %identity.user_id,
                command,
                reason = %refusal.message(),
                "T3 UI command refused"
            );
            vec![typed_failure_exit(
                &id,
                json!({
                    "_tag": "OrchestrationV2DispatchCommandError",
                    "commandId": payload.get("commandId").cloned().unwrap_or_else(|| json!("")),
                    "commandType": payload.get("type").cloned().unwrap_or_else(|| json!("")),
                    "message": refusal.message(),
                }),
            )]
        }
    }
}

/// `orchestration.launchThread`: a thread and its first message in one call,
/// answered with the projection it opens on. `resumed` is always `false`: it
/// reports a retried launch, and Moatless keeps no launch receipts to tell one.
pub(super) async fn orchestration_launch_thread(
    request: Request<OrchestrationV2ThreadLaunchInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let viewer = viewer_scope(&identity);
    let launch_error = |message: String| {
        typed_failure_exit(
            &id,
            json!({
                "_tag": "OrchestrationV2ThreadLaunchError",
                "commandId": payload.command_id.clone().unwrap_or_else(|| json!("")),
                "projectId": payload.project_id.clone().unwrap_or_else(|| json!("")),
                "message": message,
            }),
        )
    };
    let requested = payload.thread_id.as_deref();
    let reuse = payload.reuse_existing_thread.unwrap_or(false);
    if reuse && requested.is_none() {
        return vec![launch_error(
            "Reusing an existing thread requires a thread id.".to_string(),
        )];
    }
    let thread_id = requested.map_or_else(|| Uuid::new_v4().to_string(), str::to_string);
    let ctx = command_context(&state, &identity);
    let dispatched = match launch_command(&payload, &thread_id) {
        Some(command) => commands::dispatch(&ctx, &viewer, &command).await.map(drop),
        None => Ok(()),
    };
    if let Err(refusal) = dispatched {
        warn!(
            user_id = %identity.user_id,
            reason = %refusal.message(),
            "T3 UI thread launch refused"
        );
        return vec![launch_error(refusal.message())];
    }
    match thread_detail_v2(
        &state.reads,
        &state.deployment(),
        state.subtasks.relations.as_ref(),
        &viewer,
        &thread_id,
    )
    .await
    {
        Ok(Some(detail)) => vec![success_exit(
            &id,
            json!({
                "threadId": thread_id,
                "projection": detail.snapshot["projection"],
                "resumed": false,
            }),
        )],
        Ok(None) => vec![launch_error(
            "The thread started but cannot be opened from here.".to_string(),
        )],
        Err(error) => {
            error!(%error, user_id = %identity.user_id, task_id = %thread_id, "Failed to assemble a launched T3 UI thread");
            vec![launch_error(
                "The thread started but could not be read.".to_string(),
            )]
        }
    }
}

/// `orchestration.forceStopThread`: see [`ForceStop`] for each outcome. A run
/// that names no turn of this thread, such as one still queued, guards nothing.
pub(super) async fn orchestration_force_stop_thread(
    request: Request<OrchestrationV2ForceStopThreadInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload: OrchestrationV2ForceStopThreadInput { thread_id, run_id },
        state,
        identity,
        ..
    } = request;
    let turn_number = run_id.as_deref().and_then(|run| {
        run.strip_prefix(thread_id.as_str())
            .filter(|rest| rest.starts_with(':'))
            .and_then(|_| turn_number_of_run(run))
    });
    let failure = |reason: Option<&str>| {
        let mut error = json!({
            "_tag": "OrchestrationV2ForceStopThreadError",
            "threadId": thread_id,
        });
        if let Some(reason) = reason {
            error["reason"] = json!(reason);
        }
        vec![typed_failure_exit(&id, error)]
    };
    let outcome = state
        .commands
        .force_stop(&viewer_scope(&identity), &thread_id, turn_number)
        .await;
    let (outcome, shared_with) = match outcome {
        Ok(ForceStop::Released) => ("released", Vec::new()),
        Ok(ForceStop::Shared(others)) => ("shared", others),
        Ok(ForceStop::Superseded) => return failure(Some("superseded")),
        Err(refusal) => {
            warn!(
                user_id = %identity.user_id,
                task_id = %thread_id,
                reason = %refusal.message(),
                "T3 UI force stop refused"
            );
            return failure(None);
        }
    };
    vec![success_exit(
        &id,
        json!({ "outcome": outcome, "sharedWithThreadIds": shared_with }),
    )]
}

/// The V1 command a launch is carried out as: a bootstrapped
/// `thread.turn.start`, or `thread.create` without a first message. `None` when
/// an existing thread is reused with nothing to send. Of the workspace strategy
/// only `branch` is read.
pub(crate) fn launch_command(
    payload: &OrchestrationV2ThreadLaunchInput,
    thread_id: &str,
) -> Option<Value> {
    let reuse = payload.reuse_existing_thread.unwrap_or(false);
    let branch = payload
        .workspace_strategy
        .as_ref()
        .and_then(|strategy| strategy.branch.clone())
        .unwrap_or(Value::Null);
    let Some(initial) = &payload.initial_message else {
        if reuse {
            return None;
        }
        let mut command = json!({
            "type": "thread.create",
            "threadId": thread_id,
            "projectId": payload.project_id,
            "modelSelection": payload.model_selection,
            "runtimeMode": payload.runtime_mode,
            "branch": branch,
        });
        if let Some(group) = &payload.group {
            command["group"] = group.clone();
        }
        return Some(command);
    };
    let message_id = initial
        .message_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let mut command = json!({
        "type": "thread.turn.start",
        "threadId": thread_id,
        "modelSelection": payload.model_selection,
        "interactionMode": payload.interaction_mode,
        "message": {
            "messageId": message_id,
            "text": initial.text.clone().unwrap_or_else(|| json!("")),
            "context": initial.context,
            "attachments": initial.attachments.clone().unwrap_or_else(|| json!([])),
        },
    });
    if !reuse {
        command["bootstrap"] = json!({
            "createThread": {
                "projectId": payload.project_id,
                "modelSelection": payload.model_selection,
                "runtimeMode": payload.runtime_mode,
                "branch": branch,
            }
        });
        if let Some(group) = &payload.group {
            command["bootstrap"]["createThread"]["group"] = group.clone();
        }
    }
    Some(command)
}

fn projection_error(id: &RequestId, task_id: &str, message: &str) -> Value {
    typed_failure_exit(
        id,
        json!({
            "_tag": "OrchestrationV2GetThreadProjectionError",
            "threadId": task_id,
            "message": message,
        }),
    )
}

async fn read_projection(
    id: &RequestId,
    task_id: &str,
    state: &UiRpcState,
    identity: &UiRpcAuthIdentity,
) -> Result<Value, Vec<Value>> {
    match thread_detail_v2(
        &state.reads,
        &state.deployment(),
        state.subtasks.relations.as_ref(),
        &viewer_scope(identity),
        task_id,
    )
    .await
    {
        Ok(Some(mut detail)) => Ok(detail.snapshot["projection"].take()),
        Ok(None) => Err(vec![projection_error(
            id,
            task_id,
            "Conversation not found",
        )]),
        Err(error) => {
            error!(%error, user_id = %identity.user_id, %task_id, "Failed to assemble T3 UI thread projection");
            Err(vec![projection_error(
                id,
                task_id,
                "Failed to assemble the conversation",
            )])
        }
    }
}

pub(super) async fn orchestration_get_thread_projection(
    request: Request<OrchestrationV2GetThreadProjectionInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    match read_projection(&id, &payload.thread_id, &state, &identity).await {
        Ok(projection) => vec![success_exit(&id, projection)],
        Err(failure) => failure,
    }
}

/// One turn item, by id. Items here are never withheld from the projection,
/// so this answers with the same row the timeline already holds.
pub(super) async fn orchestration_get_turn_item(
    request: Request<OrchestrationV2GetTurnItemInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload: OrchestrationV2GetTurnItemInput { thread_id, item_id },
        state,
        identity,
        ..
    } = request;
    match read_projection(&id, &thread_id, &state, &identity).await {
        Ok(projection) => {
            let item = projection["turnItems"]
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| item.get("id").and_then(Value::as_str) == item_id.as_deref())
                })
                .cloned()
                .unwrap_or(Value::Null);
            vec![success_exit(&id, json!({ "item": item }))]
        }
        Err(failure) => failure,
    }
}

/// What a client that reports `detail`'s own head holds, read from the head
/// rather than sent. `None` when the thread moved while its rows were read:
/// `detail` then has changes the client was never sent.
async fn held_at_head(
    reads: &T3Reads,
    detail: &ThreadDetailV2,
    bounded: bool,
    history_gap: bool,
) -> Option<ThreadBaseline> {
    let conversations = reads.conversations();
    let projection = &detail.snapshot["projection"];
    let task_id = projection["thread"]["id"].as_str()?;
    if conversations.conversation_head(task_id).await.ok()? != detail.head {
        return None;
    }
    let mut held = ThreadBaseline::of(projection);
    if bounded {
        let mut window = projection.clone();
        bound_projection(&mut window, 0, history_gap);
        held.bounded_to(&window);
    }
    Some(held.unverified(projection))
}

impl ProtocolSession {
    /// `orchestration.subscribeThread` for a V2 client: the projection, then
    /// what changed each time the conversation moves. Only the first snapshot
    /// may be bounded: a bounded one resets the history the client paged in.
    pub(super) async fn orchestration_subscribe_thread_v2(
        &mut self,
        request: Request<OrchestrationV2SubscribeThreadInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            payload,
            state,
            identity,
            ..
        } = request;
        let viewer = viewer_scope(&identity);
        let task_id = payload.thread_id;
        let deployment = state.deployment();
        let detail = thread_detail_v2(
            &state.reads,
            &deployment,
            state.subtasks.relations.as_ref(),
            &viewer,
            &task_id,
        );
        let mut detail = match state.reads.poll_gate().run(detail).await {
            Ok(Some(detail)) => detail,
            Ok(None) => return vec![projection_error(&id, &task_id, "Conversation not found")],
            Err(error) => {
                error!(%error, user_id = %identity.user_id, %task_id, "Failed to assemble T3 UI thread snapshot");
                return vec![failure_exit(&id, "Failed to assemble the conversation")];
            }
        };
        let mut values = Vec::new();
        // Any other sequence is behind this head, inside a move that was cut
        // off, or from another database; none of them says what is held.
        let current = payload.after_sequence == Some(snapshot_sequence(detail.head));
        let compactions = Compactions {
            dedupe_bodies: payload.accept_deduped_bodies,
            compact_turn_items: payload.accept_compact_turn_items,
            compact_ids: payload.accept_compact_ids,
        };
        let held = if current {
            held_at_head(
                &state.reads,
                &detail,
                payload.accept_bounded_snapshot,
                payload.accept_history_gap,
            )
            .await
        } else {
            let shape = SnapshotShape {
                bounded: payload.accept_bounded_snapshot,
                history_gap: payload.accept_history_gap,
                compactions,
            };
            let (item, held) = watch::thread_snapshot_item(&mut detail, shape);
            values.push(item);
            Some(held)
        };
        if payload.request_completion_marker.unwrap_or(false) {
            values.push(json!({ "kind": "synchronized" }));
        }
        let watched = watch::WatchedThreadV2 {
            reads: state.reads.clone(),
            lineage: detail.lineage,
            relations: state.subtasks.relations.clone(),
            frontend_url: state.frontend_url.clone(),
            model_defaults: state.model_defaults.clone(),
            viewer,
            compactions,
            signals: state.changes.thread(&task_id),
            task_id,
            head: detail.head,
            held,
        };
        self.streams.start_produced(&id, Some(values), move |sink| {
            watch::watch_thread_v2(sink, watched)
        })
    }
}

#[cfg(test)]
mod tests;
