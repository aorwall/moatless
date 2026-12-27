use crate::attachments;
use crate::authentication::viewer_scope;
use crate::config::T3_CLIENT_CONTRACT_VERSION;
use crate::config::T3_ENVIRONMENT_LABEL;
use crate::config::UiRpcConfig;
use crate::diagnose;
use crate::oauth;
use crate::providers;
use crate::review;
use crate::scratch;
use crate::state::UiRpcState;
use moatless_types::ui_rpc::UiRpcAuthIdentity;
use moatless_types::ui_rpc::UiRpcAuthMethod;
use serde_json::Value;
use serde_json::json;
use tracing::warn;

/// Client surfaces this server cannot back, by the web client's `FeatureName`
/// in `apps/web/src/fork/features.ts`; the client hides each one listed. Drop a
/// name here when the methods behind it are served.
const UNSUPPORTED_SURFACES: &[&str] = &[
    "turnDiffs",
    "projectManagement",
    "openInEditor",
    "serverAdministration",
    "providerConfiguration",
    "diagnostics",
    "connections",
    // A paired device holds the whole grant (`crate::access`), so the Create
    // link dialog offers no permissions to narrow it to.
    "pairingScopes",
    "assistantStreaming",
    "serverUpdateBanner",
    "projectGrouping",
    "worktreeSelection",
    "browserHistory",
    "snapShots",
    "checkpointFileRestore",
    "deviceHub",
    "scheduledTasks",
    "defaultModelSetting",
    "defaultAccessModeSetting",
    "serverBehaviorSettings",
];

pub(crate) fn descriptor(config: &UiRpcConfig) -> Value {
    let mut descriptor = json!({
        "environmentId": config.environment_id,
        "label": T3_ENVIRONMENT_LABEL,
        "platform": {
            "os": platform_os(),
            "arch": platform_arch()
        },
        "serverVersion": T3_CLIENT_CONTRACT_VERSION,
        // A client that reads no key here assumes protocol 1, which this
        // server does not speak, and refuses to connect.
        "orchestrationProtocolVersion": 2,
        "capabilities": {
            // `message.dispatch` may omit the model and runtime context.
            "serverResolvedCommandContext": true,
            "sideChats": true,
            "repositoryIdentity": false,
            "connectionProbe": true,
            "threadSettlement": true,
            "threadSnooze": true,
            // `thread.auto-settle.set`, and `autoSettleDisabledAt` on a row,
            // stored per viewer on their follow as the pin is.
            "threadAutoSettleOptOut": true,
            // `lastVisitedAt` is the viewer's read receipt, which
            // `thread.visit` and `thread.mark-unread` move.
            "threadVisitedTracking": true,
            // Whether `thread.visibility.set` is understood, and whether a
            // conversation row carries `visibility`. One flag for the pair: a
            // client that cannot read the current value has nothing to label
            // the control with.
            "threadVisibility": true,
            // No `serverBrowser`, though the agent's browser is streamed: a
            // client that reads it opens people's own previews in that browser,
            // which only the agent controls. A streamed tab says so itself.
            // Whether `thread.follow` and `thread.unfollow` are understood. A
            // listing here is the open work a viewer follows rather than every
            // thread there is, so a client that cannot follow has no way to put
            // a thread it reached by link into the sidebar, and no way out of
            // one it did.
            "threadFollow": true,
            // Whether `threads.browse` is understood. A listing is what this
            // viewer follows, so without this a client has no way to reach the
            // work of somebody who is not them, and must offer no filter for
            // it at all.
            "threadBrowse": true,
            // Whether a turn naming another harness's instance switches a
            // started thread to it. Absent, a client locks the provider picker
            // once the thread has started.
            "threadProviderSwitch": true,
            // Whether `sandbox.subscribeStatus` is understood. Absent, a client
            // has to poll `sandbox.status` to notice a sandbox that started
            // after its panel opened, so this is what lets it stop.
            "sandboxStatusPush": true,
            // Whether `sandbox.status` reports `agentStatus` alongside the
            // lifecycle state. Absent, a client cannot tell "this server does
            // not say" from "this agent is idle", so the panel has nothing to
            // show; present, the key is there whenever the sandbox is up.
            "sandboxAgentStatus": true,
            // Whether `sandbox.status` reports the commands registered through
            // `moat cmd`. The agent reports `idle` while one runs, so absent
            // this a client cannot tell a Task that is mid-build from one with
            // nothing left to do, and shows no command rows at all.
            "sandboxCommands": true,
            // Whether the sandbox panel's five methods are understood:
            // `sandbox.subscribeDetail`, `restart`, `redeploy`, `cleanup` and
            // `setIdleTimeout`. One flag for the set, because a client that has
            // any of them opens the panel and a client that has none of them
            // must not offer it at all.
            "sandboxDetail": true,
            // Whether `scripts.run` is understood. Scripts still list on the
            // project without this, but a client only shows the run control
            // where the server can run it. T3's own server omits this key
            // and answers `scripts.run` with `UnsupportedMethodError`.
            "workspaceScripts": true,
            // Whether `scripts.listForThread` is understood. A Task may declare
            // Scripts of its own, which its project does not carry and its
            // project's listing therefore cannot show; a client without this
            // key lists the project's alone and never asks.
            "taskScripts": true,
            // Whether `preview.stopLocalServer` is understood. The servers a
            // Thread lists are its running Scripts with a port, so each one
            // stops by ending its Script's session.
            "localServerStop": true,
            // Whether `thread.pull-request.link` and `.unlink` are understood,
            // and whether a conversation row carries `pullRequests`. One flag
            // for the set: a client that cannot read the current links has
            // nothing to unlink, and `linkedPullRequest` beside them is the
            // single reference a client from before this key reads instead.
            "threadPullRequests": true,
            // `pullRequests.list` over each readable project's primary GitHub
            // repository, its pull requests' reads, and their writes made with
            // the viewer's own credential. Stacks and viewed files are refused.
            "pullRequests": true,
            // `pullRequests.subscribeLinkedThreadRefreshes`. Absent, a client
            // polls `pullRequests.linkedThreads` every ten seconds.
            "linkedThreadRefreshes": true,
            // `issues.*` over the Linear team each Workspace declares, and
            // `thread.issue.link`/`.unlink` with `issues` on each thread row.
            // Reactions and templates are refused, `issueTrackers.list` is
            // read-only.
            "issues": true,
            "issueLinkedThreads": true,
            // `thread.pin`, `thread.unpin`, `thread.pin.reorder` and
            // `thread.active.reorder`, stored per viewer on their follow.
            "threadPinning": true,
            "threadPinReorder": true,
            "threadActiveReorder": true,
            // `thread.stop`, which ends this Task's turn without the client
            // naming a run; child Tasks keep running.
            "threadStop": true,
            // `orchestration.forceStopThread`, offered once a Stop's turn item
            // carries `unresponsiveAt`. It stops the Sandbox to kill the agent.
            "threadForceStop": true,
            // `regenerateTitle` on `thread.meta.update`, which renames the
            // Task with the completion model, or asks the agent without one.
            // Absent, a client hides the action.
            "threadTitleRegeneration": true,
            // `freshContext` on `message.dispatch` starts a new agent session
            // in the same Task, which is what `/clear` sends. Absent, a client
            // offers no `/clear`.
            "freshContext": true,
            // A turn's `context` records are understood: folded into its text
            // by `message_context`. Absent, a client folds them itself.
            "inlineMessageContext": true,
            // `thread.pull-request.watch` still mutes server-side; false
            // because no link carries `watch` for the toggle to read (see
            // docs/deferred-changes.md).
            "threadPullRequestWatch": false,
            // The `/api/v1` REST API and its cookie login share this origin.
            // Absent, the client offers T3 pairing and no administration pages.
            "moatlessApi": true,
            "unsupportedSurfaces": UNSUPPORTED_SURFACES
        }
    });

    // `thread.group.set`, `group` on a row and on a launch, and the viewer's
    // `threadGroupsEnabled` setting. Inserted here: one more key in the literal
    // above passes `json!`'s recursion limit.
    if let Some(capabilities) = descriptor["capabilities"].as_object_mut() {
        capabilities.insert("threadGroups".into(), json!(true));
        // `hostPressureUpdated` on the config stream. Absent, a client drops
        // the pressure it holds each time it reconnects.
        capabilities.insert("hostPressure".into(), json!(true));
        // `review.getDiffPreview` answers `files`, up to 32 of one comparison,
        // with one source each. Absent, a client reads each file alone.
        capabilities.insert("reviewFileGroups".into(), json!(true));
    }

    // Both keys are `optionalKey`, absent rather than false when uploads
    // can't be served: `null` fails the client's descriptor decode outright.
    //
    // `attachmentUploads` moves the composer off the inline data-URL path
    // once a URL can be signed (see [`attachments`]); inline stays served
    // either way, for clients that haven't read it.
    if config.attachment_uploads
        && let Some(capabilities) = descriptor["capabilities"].as_object_mut()
    {
        capabilities.insert("attachmentUploads".into(), json!(true));
        // What a turn may carry beyond images, and how large. Absent, a
        // client offers no file picker at all.
        capabilities.insert(
            "fileAttachments".into(),
            json!({ "maxUploadBytes": attachments::MAX_FILE_BYTES }),
        );
    }

    // Absent rather than false for the same decode reason, and reported only
    // where a hub is configured: the client keeps a source event it has already
    // received until a snapshot without this key clears it, so a deployment
    // that lost its hub has to stop declaring the capability to clear the rows.
    if config.usage_limit_sources
        && let Some(capabilities) = descriptor["capabilities"].as_object_mut()
    {
        capabilities.insert("usageLimitSources".into(), json!(true));
    }

    descriptor
}

pub(crate) fn auth_descriptor(state: &UiRpcState) -> Value {
    json!({
        "policy": "remote-reachable",
        // A pairing code is T3's `one-time-token`, and this is where a client
        // reads that pairing is on offer at all: the mobile app shows the flow
        // for what the environment says it accepts.
        "bootstrapMethods": ["one-time-token"],
        "sessionMethods": ["browser-session-cookie", "bearer-access-token"],
        "sessionCookieName": state.session_cookie_name.as_ref()
    })
}

/// The deployment's grant, plus `access:write` for a browser session: the
/// pairing and revoke routes in [`crate::access`] answer only that caller.
fn session_scopes(method: Option<UiRpcAuthMethod>) -> Vec<&'static str> {
    let mut scopes: Vec<&'static str> = oauth::GRANTED_SCOPES
        .iter()
        .map(|scope| scope.as_str())
        .collect();
    if method == Some(UiRpcAuthMethod::SessionCookie) {
        scopes.push(oauth::Scope::AccessWrite.as_str());
    }
    scopes
}

/// What a client is told about the session it is already holding.
///
/// `sessionMethod` reports the credential this request actually arrived with,
/// not the one the browser would have used, so a paired device asking what it's
/// holding isn't told it's holding a cookie.
pub(crate) fn session_state(state: &UiRpcState, method: Option<UiRpcAuthMethod>) -> Value {
    json!({
        "authenticated": true,
        "auth": auth_descriptor(state),
        "scopes": session_scopes(method),
        "sessionMethod": match method {
            Some(UiRpcAuthMethod::SessionCookie | UiRpcAuthMethod::ApiKeySession) | None => {
                "browser-session-cookie"
            }
            Some(UiRpcAuthMethod::ApiKey) | Some(UiRpcAuthMethod::WebSocketTicket) => "bearer-access-token",
        }
    })
}

/// Now, in the format the contract's `IsoDateTime` decodes.
pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) async fn server_config(
    state: &UiRpcState,
    identity: &UiRpcAuthIdentity,
    workspace_snapshots: &[crate::skills::WorkspaceSnapshot],
) -> Value {
    let agents = state.agents.list(&viewer_scope(identity)).await;
    // `otlpTracesEnabled` is this backend's own span export; `otlpTracesUrl` is
    // where the client's spans are forwarded ([`observability`]). Two knobs, and
    // the Settings panel's one sentence reads true only when both name the same
    // collector.
    let mut observability = json!({
        "logsDirectoryPath": "/moatless/logs",
        "localTracingEnabled": false,
        "otlpTracesEnabled": state.rpc.otlp_traces_enabled,
        "otlpMetricsEnabled": false
    });
    // The contract declares this key optional, not nullable, so an unset
    // collector omits it — a `null` would fail the client's config decode and
    // take the whole connection down with it.
    if let Some(endpoint) = state.client_traces.endpoint() {
        observability["otlpTracesUrl"] = json!(endpoint);
    }
    let mut config = json!({
        "environment": descriptor(&state.rpc),
        "auth": auth_descriptor(state),
        "cwd": "/moatless",
        // A shell runs in a Task's sandbox, never on this server, so its
        // `file://` links carry the sandbox's name.
        "hostname": moatless_types::sandbox::SANDBOX_HOSTNAME,
        "serverTime": now_rfc3339(),
        "keybindingsConfigPath": "/moatless/keybindings.json",
        "keybindings": [],
        "issues": [],
        "providers": providers::providers(
            &agents,
            &state.model_defaults,
            &now_rfc3339(),
            workspace_snapshots,
        ),
        "availableEditors": [],
        "observability": observability,
        "settings": crate::server_settings::viewer_settings(state, identity).await,
        "shellResumeCompletionMarker": true,
        // The client pages older settled threads only beside families, which
        // is where it finds an older thread's relatives.
        "shellThreadFamilies": true,
        "shellOlderSettled": true,
        "threadResumeCompletionMarker": true,
        "threadFind": true,
        "threadFindProgressive": true,
        "threadLinkMetadata": true,
        // `secrets.storePasted` saves a task secret, where the contract's
        // `pastedSecretFiles` promises a file the agent reads.
        "pastedTaskSecrets": true
    });
    // `optionalKey`: absent, the client offers no way to start a thread
    // without a project.
    if let Some(workspace_id) = scratch::scratch_workspace(
        state.reads.workspaces(),
        &viewer_scope(identity),
        state.rpc.scratch_workspace.as_deref(),
    )
    .await
    {
        config["scratchWorkspaceRoot"] = json!(scratch::scratch_root(&workspace_id));
    }
    // Set per viewer rather than in `descriptor`: it depends on which
    // Workspaces they may read.
    match diagnose::workspace(
        state.reads.workspaces(),
        &viewer_scope(identity),
        &state.rpc.diagnose,
    )
    .await
    {
        Ok(Some(_)) => config["environment"]["capabilities"]["triage"] = json!(true),
        Ok(None) => {}
        Err(error) => warn!(%error, "Failed to list Workspaces for a diagnosis"),
    }
    config
}

/// The config stream's first event: `config` whole, or `snapshotUnchanged` when
/// `known_digest` names the same content.
///
/// The digest covers all of `config` except the times that differ on every
/// read, and `snapshotUnchanged` carries those.
pub(crate) fn snapshot_event(config: Value, known_digest: Option<&str>) -> Value {
    let digest = config_digest(&config);
    if known_digest != Some(digest.as_str()) {
        return json!({
            "version": 1,
            "type": "snapshot",
            "digest": digest,
            "config": config
        });
    }
    let stamps: Vec<Value> = config["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|provider| {
            json!({
                "instanceId": provider["instanceId"],
                "checkedAt": provider["checkedAt"]
            })
        })
        .collect();
    json!({
        "version": 1,
        "type": "snapshotUnchanged",
        "serverTime": config["serverTime"],
        "providerCheckStamps": stamps
    })
}

fn config_digest(config: &Value) -> String {
    let mut content = config.clone();
    content["serverTime"] = Value::Null;
    for provider in content["providers"].as_array_mut().into_iter().flatten() {
        provider["checkedAt"] = Value::Null;
    }
    review::sha256_hex(&content.to_string())
}

/// The config stream's carrier for hub quota.
pub(crate) fn sources_event(sources: Value) -> Value {
    json!({
        "version": 1,
        "type": "usageLimitSourcesUpdated",
        "payload": { "sources": sources }
    })
}

pub(crate) fn platform_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unknown"
    }
}

pub(crate) fn platform_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x64"
    } else {
        "other"
    }
}
