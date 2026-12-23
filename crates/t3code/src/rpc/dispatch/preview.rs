//! The `preview.*` methods.

use crate::authentication::viewer_scope;
use crate::local_servers;
use crate::local_servers::StopInput;
use crate::oauth::Scope;
use crate::preview;
use crate::preview::PreviewInput;
use crate::rpc::envelope::success_exit;
use crate::rpc::errors::preview_answer;
use crate::rpc::errors::stop_local_server_failure_exit;
use crate::rpc::table::MethodTable;
use crate::rpc::table::Request;
use serde_json::Value;

pub(super) fn preview_methods() -> MethodTable {
    MethodTable::new()
        .session("preview.close", Scope::OrchestrationOperate, preview_close)
        .detached("preview.list", Scope::OrchestrationRead, preview_list)
        .session(
            "preview.navigate",
            Scope::OrchestrationOperate,
            preview_navigate,
        )
        .session("preview.open", Scope::OrchestrationOperate, preview_open)
        .session(
            "preview.reportStatus",
            Scope::OrchestrationOperate,
            preview_report_status,
        )
        .session(
            "preview.resize",
            Scope::OrchestrationOperate,
            preview_resize,
        )
        .session(
            "preview.stopLocalServer",
            Scope::OrchestrationOperate,
            preview_stop_local_server,
        )
}

/// Ends the Script serving a listed port; see [`local_servers::stop`].
pub(super) async fn preview_stop_local_server(request: Request<StopInput>) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    match local_servers::stop(
        &state.scripts,
        state.reads.conversations(),
        state.sandboxes.as_ref(),
        &state.terminal,
        &viewer_scope(&identity),
        &payload,
    )
    .await
    {
        Ok(()) => vec![success_exit(&id, Value::Null)],
        Err(error) => vec![stop_local_server_failure_exit(&id, &error, &identity)],
    }
}

pub(super) async fn preview_list(request: Request<PreviewInput>) -> Vec<Value> {
    let Request {
        id,
        scope,
        payload,
        state,
        identity,
        shared,
        ..
    } = request;
    preview_answer(
        &id,
        scope,
        preview::list(
            &state.preview,
            &viewer_scope(&identity),
            &shared.browser_leases,
            &payload,
        )
        .await,
    )
}

pub(super) async fn preview_open(request: Request<PreviewInput>) -> Vec<Value> {
    let Request {
        id,
        scope,
        payload,
        state,
        identity,
        ..
    } = request;
    preview_answer(
        &id,
        scope,
        preview::open(&state.preview, &viewer_scope(&identity), &payload).await,
    )
}

pub(super) async fn preview_navigate(request: Request<PreviewInput>) -> Vec<Value> {
    let Request {
        id,
        scope,
        payload,
        state,
        identity,
        ..
    } = request;
    preview_answer(
        &id,
        scope,
        preview::navigate(&state.preview, &viewer_scope(&identity), &payload).await,
    )
}

pub(super) async fn preview_resize(request: Request<PreviewInput>) -> Vec<Value> {
    let Request {
        id,
        scope,
        payload,
        state,
        identity,
        ..
    } = request;
    preview_answer(
        &id,
        scope,
        preview::resize(&state.preview, &viewer_scope(&identity), &payload).await,
    )
}

/// The three void methods answer `null` rather than a snapshot, matching the
/// contract's declared success type.
pub(super) async fn preview_report_status(request: Request<PreviewInput>) -> Vec<Value> {
    let Request {
        id,
        scope,
        payload,
        state,
        identity,
        ..
    } = request;
    preview_answer(
        &id,
        scope,
        preview::report_status(&state.preview, &viewer_scope(&identity), &payload)
            .await
            .map(|()| Value::Null),
    )
}

pub(super) async fn preview_close(request: Request<PreviewInput>) -> Vec<Value> {
    let Request {
        id,
        scope,
        payload,
        state,
        identity,
        ..
    } = request;
    preview_answer(
        &id,
        scope,
        preview::close(&state.preview, &viewer_scope(&identity), &payload)
            .await
            .map(|()| Value::Null),
    )
}
