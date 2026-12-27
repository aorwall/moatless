//! Methods that answer for the deployment itself.

use crate::authentication::viewer_scope;
use crate::config::T3_CLIENT_CONTRACT_VERSION;
use crate::diagnose;
use crate::diagnose::PrepareTriageInput;
use crate::git_actions;
use crate::oauth::Scope;
use crate::providers;
use crate::rpc::config::now_rfc3339;
use crate::rpc::config::platform_arch;
use crate::rpc::config::platform_os;
use crate::rpc::config::server_config;
use crate::rpc::envelope::failure_exit;
use crate::rpc::envelope::success_exit;
use crate::rpc::envelope::typed_failure_exit;
use crate::rpc::errors::unsupported_exit_because;
use crate::rpc::metrics as rpc_metrics;
use crate::rpc::session::resolve_workspace_skills;
use crate::rpc::table::MethodTable;
use crate::rpc::table::Request;
use crate::server_settings::PatchRefusal;
use crate::server_settings::settings_object;
use crate::server_settings::stored_patch;
use crate::usage;
use crate::usage::UsageSummaryInput;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use tracing::warn;

pub(super) fn server_methods() -> MethodTable {
    MethodTable::new()
        .session(
            "cloud.getRelayClientStatus",
            Scope::RelayRead,
            cloud_get_relay_client_status,
        )
        .detached(
            "provider.consumeResetCredit",
            Scope::OrchestrationOperate,
            provider_consume_reset_credit,
        )
        .detached(
            "server.discoverSourceControl",
            Scope::OrchestrationRead,
            server_discover_source_control,
        )
        .detached(
            "server.getConfig",
            Scope::OrchestrationRead,
            server_get_config,
        )
        .detached(
            "server.getUsageSummary",
            Scope::OrchestrationRead,
            server_get_usage_summary,
        )
        .detached(
            "server.prepareTriage",
            Scope::OrchestrationOperate,
            server_prepare_triage,
        )
        .session("server.probe", Scope::OrchestrationRead, server_probe)
        .detached(
            "server.refreshProviders",
            Scope::OrchestrationOperate,
            server_refresh_providers,
        )
        .session(
            "server.reportClientActivity",
            Scope::OrchestrationRead,
            server_report_client_activity,
        )
        .session(
            "server.updateSettings",
            Scope::OrchestrationOperate,
            server_update_settings,
        )
}

pub(super) async fn server_probe(request: Request<IgnoredAny>) -> Vec<Value> {
    vec![success_exit(
        &request.id,
        json!({ "serverTime": now_rfc3339() }),
    )]
}

/// The contract's `server.updateSettings` payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServerUpdateSettingsInput {
    patch: Map<String, Value>,
    provider_instance_mutation: Option<IgnoredAny>,
}

/// Saves the settings a viewer keeps for themselves; see
/// [`stored_patch`] for which. Answers, and pushes on this connection's
/// open config stream, the whole settings object as it now reads.
pub(super) async fn server_update_settings(
    request: Request<ServerUpdateSettingsInput>,
) -> Vec<Value> {
    let Request {
        id,
        tag,
        payload,
        state,
        identity,
        shared,
        ..
    } = request;
    let refused = |message: String| vec![unsupported_exit_because(&id, tag, message)];
    if payload.provider_instance_mutation.is_some() {
        return refused("Provider instances are configured by this deployment.".into());
    }
    let patch = match stored_patch(&payload.patch) {
        Ok(patch) => patch,
        Err(PatchRefusal::Unsupported(keys)) => {
            return refused(format!(
                "This server does not save {}.",
                keys.iter()
                    .map(|key| format!("`{key}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Err(PatchRefusal::Invalid { key, message }) => {
            return vec![failure_exit(&id, format!("`{key}` {message}"))];
        }
    };
    let stored = match state.viewer_settings.merge(&identity.user_id, patch).await {
        Ok(stored) => stored,
        Err(error) => {
            warn!(%tag, user_id = %identity.user_id, %error, "T3 viewer settings write failed");
            return vec![failure_exit(
                &id,
                "This deployment could not save the settings.",
            )];
        }
    };
    let settings = settings_object(stored);
    let mut frames = vec![success_exit(&id, settings.clone())];
    if let Some(stream) = shared.config_stream.opened() {
        frames.push(json!({
            "_tag": "Chunk",
            "requestId": stream.wire(),
            "values": [{
                "version": 1,
                "type": "settingsUpdated",
                "payload": { "settings": settings }
            }]
        }));
    }
    frames
}

/// Accepted and dropped, never refused.
///
/// Moatless runs agents in Sandboxes no browser tab is attached to, so this
/// per-focus-change report is meaningless here, and refusing it would just be
/// noise.
pub(super) async fn server_report_client_activity(request: Request<IgnoredAny>) -> Vec<Value> {
    vec![success_exit(&request.id, Value::Null)]
}

pub(super) async fn cloud_get_relay_client_status(request: Request<IgnoredAny>) -> Vec<Value> {
    vec![success_exit(
        &request.id,
        json!({
            "status": "unsupported",
            "platform": platform_os(),
            "arch": platform_arch(),
            "version": T3_CLIENT_CONTRACT_VERSION
        }),
    )]
}

pub(super) async fn server_get_config(request: Request<IgnoredAny>) -> Vec<Value> {
    let Request {
        id,
        state,
        identity,
        shared,
        ..
    } = request;
    let snapshots = shared.workspace_snapshots.published();
    vec![success_exit(
        &id,
        server_config(&state, &identity, &snapshots).await,
    )]
}

/// `server.prepareTriage`: where a diagnosis runs and the text it starts from.
/// Creates nothing; the client opens a draft the person sends themselves.
pub(super) async fn server_prepare_triage(request: Request<PrepareTriageInput>) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let viewer = viewer_scope(&identity);
    let failure = |message: &str| {
        vec![typed_failure_exit(
            &id,
            json!({
                "_tag": "ServerPrepareTriageError",
                "cause": { "message": message },
            }),
        )]
    };
    let configured = &state.rpc.diagnose;
    let project_id = match diagnose::workspace(state.reads.workspaces(), &viewer, configured).await
    {
        Ok(Some(project_id)) => project_id,
        Ok(None) => {
            rpc_metrics::refused();
            return failure("No Workspace you can open is set up for diagnosing problems.");
        }
        Err(error) => {
            warn!(%error, "Failed to list Workspaces for a diagnosis");
            return failure("Your Workspaces could not be read. Try again.");
        }
    };
    let thread_id = diagnose::nameable_thread(
        state.reads.conversations(),
        &viewer,
        payload.thread_id.as_deref(),
    )
    .await;
    let prompt = diagnose::prompt(
        &payload,
        thread_id,
        T3_CLIENT_CONTRACT_VERSION,
        state.rpc.backend_commit,
    );
    vec![success_exit(
        &id,
        json!({ "prompt": prompt, "projectId": project_id }),
    )]
}

/// The contract's `server.refreshProviders` payload, as far as it is read.
#[derive(Deserialize)]
pub(super) struct ServerRefreshProvidersInput {
    cwd: Option<String>,
}

/// Publishes a fresh provider list twice: as the reply, which is what stops the
/// composer asking again, and on the open config stream, which is what fills
/// the menu.
pub(super) async fn server_refresh_providers(
    request: Request<ServerRefreshProvidersInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        shared,
        ..
    } = request;
    if let Some(cwd) = payload.cwd {
        resolve_workspace_skills(&state, &identity, &cwd, &shared.workspace_snapshots).await;
    }
    let agents = state.agents.list(&viewer_scope(&identity)).await;
    let providers = providers::providers(
        &agents,
        &state.model_defaults,
        &now_rfc3339(),
        &shared.workspace_snapshots.published(),
    );
    let mut frames = vec![success_exit(&id, json!({ "providers": providers.clone() }))];
    if let Some(stream) = shared.config_stream.opened() {
        frames.push(json!({
            "_tag": "Chunk",
            "requestId": stream.wire(),
            "values": [{
                "version": 1,
                "type": "providerStatuses",
                "payload": { "providers": providers }
            }]
        }));
    }
    frames
}

pub(super) async fn server_get_usage_summary(request: Request<UsageSummaryInput>) -> Vec<Value> {
    let Request {
        id,
        tag,
        payload,
        state,
        identity,
        ..
    } = request;
    let window = match usage::window_from(&payload) {
        Ok(window) => window,
        Err(detail) => {
            return vec![typed_failure_exit(
                &id,
                json!({
                    "_tag": "UsageReadError",
                    "reason": "invalidWindow",
                    "detail": detail,
                }),
            )];
        }
    };
    let started = std::time::Instant::now();
    match state.usage.buckets(&viewer_scope(&identity), &window).await {
        Ok(rows) => {
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            vec![success_exit(
                &id,
                usage::summary(
                    &window,
                    payload.model_filter().as_ref(),
                    &rows,
                    &now_rfc3339(),
                    elapsed,
                ),
            )]
        }
        // The cause is logged, not sent: it names tables and columns, and the
        // client renders `detail` verbatim.
        Err(cause) => {
            warn!(%tag, user_id = %identity.user_id, %cause, "T3 usage read failed");
            vec![typed_failure_exit(
                &id,
                json!({
                    "_tag": "UsageReadError",
                    "reason": "scanFailed",
                    "detail": "This deployment could not read usage.",
                }),
            )]
        }
    }
}

/// The contract's `ProviderConsumeResetCreditInput`: a provider instance's own
/// credit, or one on a usage-limit source's account.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_field_names,
    reason = "the contract's field names, each an id"
)]
pub(super) struct ConsumeResetCreditInput {
    instance_id: Option<String>,
    source_id: Option<String>,
    account_id: Option<String>,
    credit_id: Option<String>,
}

/// Only a hub account banks credits here: no provider instance reads its
/// own provider account, so an `instanceId` credit is refused as T3 refuses
/// one for a provider that banks none.
pub(super) async fn provider_consume_reset_credit(
    request: Request<ConsumeResetCreditInput>,
) -> Vec<Value> {
    let Request {
        id, payload, state, ..
    } = request;
    let (Some(source_id), Some(account_id), Some(credit_id)) = (
        payload.source_id.as_deref(),
        payload.account_id.as_deref(),
        payload.credit_id.as_deref(),
    ) else {
        return vec![typed_failure_exit(
            &id,
            json!({
                "_tag": "ProviderSetupError",
                "instanceId": payload.instance_id.unwrap_or_default(),
                "operation": "consume-reset-credit",
                "detail": "This provider does not bank reset credits.",
            }),
        )];
    };
    match state
        .usage_limit_sources
        .consume_reset_credit(source_id, account_id, credit_id)
        .await
    {
        Ok(result) => vec![success_exit(&id, result)],
        Err(detail) => vec![typed_failure_exit(
            &id,
            json!({ "_tag": "UsageLimitSourceError", "detail": detail }),
        )],
    }
}

pub(super) async fn server_discover_source_control(request: Request<IgnoredAny>) -> Vec<Value> {
    let Request {
        id,
        state,
        identity,
        ..
    } = request;
    let github = state
        .source_control_auth
        .github_identity(&viewer_scope(&identity))
        .await;
    vec![success_exit(&id, git_actions::discovery(github.as_ref()))]
}
