//! What `get_config` publishes — providers, skills, the hub — and what an open
//! config stream sends after it.

use super::fixtures::*;
use super::*;

#[tokio::test]
async fn get_config_returns_minimal_decodable_wire_shape() {
    let mut connection = connection();
    let output = connection
        .exchange(
            &request("1", "server.getConfig", json!({})),
            &state(),
            &viewer(),
        )
        .await;
    assert_eq!(output.frames[0]["_tag"], "Exit");
    assert_eq!(output.frames[0]["exit"]["_tag"], "Success");
    assert_eq!(
        output.frames[0]["exit"]["value"]["environment"]["environmentId"],
        environment_id(&stub_identity()),
        "the reported environment id is the configured name and the \
         database's digest"
    );
    assert_eq!(
        output.frames[0]["exit"]["value"]["auth"]["sessionCookieName"],
        "moatless_session"
    );
    assert_eq!(
        output.frames[0]["exit"]["value"]["auth"]["policy"],
        "remote-reachable"
    );
    assert_eq!(
        output.frames[0]["exit"]["value"]["auth"]["bootstrapMethods"],
        json!(["one-time-token"]),
        "a client reads here that it may pair with a code"
    );
    assert_eq!(
        output.frames[0]["exit"]["value"]["auth"]["sessionMethods"],
        json!(["browser-session-cookie", "bearer-access-token"])
    );
    assert_eq!(
        output.frames[0]["exit"]["value"]["threadResumeCompletionMarker"], true,
        "do not advertise this unless subscribeThread can emit synchronized"
    );
}

/// The composer is disabled while the provider list is empty
/// (`ChatView.logic.ts` has nothing to resolve a model against), so this is the
/// frame that decides whether anybody can type at all.
#[tokio::test]
async fn get_config_publishes_one_provider_per_agent_kind() {
    let mut connection = connection();
    let output = connection
        .exchange(
            &request("1", "server.getConfig", json!({})),
            &state(),
            &viewer(),
        )
        .await;

    let providers = output.frames[0]["exit"]["value"]["providers"]
        .as_array()
        .expect("the config carries a provider list");
    assert_eq!(
        providers
            .iter()
            .map(|provider| provider["instanceId"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["claudeAgent", "codex", "pi", "mini-swe", "antigravity"]
    );
    for provider in providers {
        assert!(
            !provider["models"].as_array().unwrap().is_empty(),
            "{} published no models, so its composer resolves nothing",
            provider["instanceId"]
        );
    }
}

/// T3 reads a provider's enabled state from settings and defaults Pi to off, so
/// a config without this entry publishes Pi but the picker never lists it.
#[tokio::test]
async fn get_config_enables_pi_in_settings() {
    let mut connection = connection();
    let output = connection
        .exchange(
            &request("1", "server.getConfig", json!({})),
            &state(),
            &viewer(),
        )
        .await;

    assert_eq!(
        output.frames[0]["exit"]["value"]["settings"]["providerInstances"]["pi"],
        json!({ "driver": "pi", "enabled": true })
    );
    assert_eq!(
        output.frames[0]["exit"]["value"]["settings"]["providerInstances"]["mini-swe"],
        json!({"driver":"mini-swe","enabled":true})
    );
    assert_eq!(
        output.frames[0]["exit"]["value"]["settings"]["providerInstances"]["antigravity"],
        json!({"driver":"antigravity","enabled":true})
    );
}

/// T3 calls `refreshProviders` when a person opens the picker, and merges the
/// answer into the same state the config populated. Two lists that disagree
/// would move a thread's provider under it.
#[tokio::test]
async fn refreshing_providers_returns_what_the_config_already_published() {
    let mut connection = connection();
    let state = state();
    let config = connection
        .exchange(
            &request("1", "server.getConfig", json!({})),
            &state,
            &viewer(),
        )
        .await;
    let refreshed = connection
        .exchange(
            &request("2", "server.refreshProviders", json!({})),
            &state,
            &viewer(),
        )
        .await;

    let published = &config.frames[0]["exit"]["value"]["providers"];
    let refreshed = &refreshed.frames[0]["exit"]["value"]["providers"];
    // `checkedAt` is stamped per call and is the one field allowed to
    // differ; everything a client routes on has to match.
    let strip = |list: &Value| -> Vec<Value> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|provider| {
                let mut provider = provider.clone();
                provider.as_object_mut().unwrap().remove("checkedAt");
                provider
            })
            .collect()
    };
    assert_eq!(strip(published), strip(refreshed));
}

/// The composer refreshes providers with the `cwd` it is about to send from,
/// and reads the skills for its `/` menu off the snapshot that comes back.
#[tokio::test]
async fn refreshing_providers_for_a_cwd_publishes_that_workspace_s_skills() {
    let mut connection = connection();
    let refreshed = connection
        .exchange(
            &request(
                "1",
                "server.refreshProviders",
                json!({ "cwd": "/moatless/workspaces/ws-1" }),
            ),
            &state(),
            &viewer(),
        )
        .await;

    let snapshot = &refreshed.frames[0]["exit"]["value"]["providers"][0]["workspaceSnapshots"][0];
    assert_eq!(snapshot["cwd"], "/moatless/workspaces/ws-1");
    assert_eq!(snapshot["skills"][0]["name"], "git-workflow");
    assert_eq!(snapshot["skills"][0]["description"], "Commit and PR flow");
    assert_eq!(snapshot["skills"][0]["scope"], "repo");
}

/// A command is the harness's own, so only the provider whose session
/// reported it lists it; Codex runs no slash command through Moatless.
#[tokio::test]
async fn refreshing_providers_for_a_cwd_publishes_each_harness_s_own_commands() {
    let mut connection = connection();
    let refreshed = connection
        .exchange(
            &request(
                "1",
                "server.refreshProviders",
                json!({ "cwd": "/moatless/workspaces/ws-1" }),
            ),
            &state(),
            &viewer(),
        )
        .await;

    let providers = refreshed.frames[0]["exit"]["value"]["providers"]
        .as_array()
        .unwrap();
    let commands = |instance: &str| {
        let provider = providers
            .iter()
            .find(|provider| provider["instanceId"] == instance)
            .unwrap();
        provider["workspaceSnapshots"][0]["slashCommands"].clone()
    };
    let claude = commands("claudeAgent");
    let names: Vec<&str> = claude
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert_eq!(names, vec!["compact", "review-pr"]);
    assert_eq!(commands("codex"), json!([]));
}

/// `usageLimitSources` is carried beside the config snapshot, so an opted-in
/// client sees the current hub quota as soon as it connects.
#[tokio::test]
async fn an_opted_in_config_subscriber_gets_the_hub_beside_the_snapshot() {
    let mut session = session();
    let mut state = state();
    state.rpc = Arc::new(UiRpcConfig {
        usage_limit_sources: true,
        ..UiRpcConfig::clone(&state.rpc)
    });
    state.usage_limit_sources = crate::usage_limit_sources::UsageLimitSources::fixed(json!([{
        "id": "cliproxy",
        "kind": "cliproxy",
        "label": "CLIProxyAPI",
        "checkedAt": "2026-09-06T12:00:00.000Z",
        "accounts": []
    }]));

    let subscribed = session
        .handle_json(
            &request(
                "1",
                "subscribeServerConfig",
                json!({ "usageLimitSources": true }),
            ),
            &state,
            &viewer(),
        )
        .await;

    let values = &subscribed.frames[0]["values"];
    assert_eq!(values[0]["type"], "snapshot");
    assert_eq!(values[1]["type"], "usageLimitSourcesUpdated");
    assert_eq!(values[1]["payload"]["sources"][0]["label"], "CLIProxyAPI");
}

/// A client that did not opt in decodes the stream against an event union
/// without this member, so one would take the whole connection down.
#[tokio::test]
async fn a_client_that_did_not_opt_in_is_sent_no_hub_event() {
    let mut session = session();
    let mut state = state();
    state.usage_limit_sources =
        crate::usage_limit_sources::UsageLimitSources::fixed(json!([{ "id": "cliproxy" }]));

    let subscribed = session
        .handle_json(
            &request("1", "subscribeServerConfig", json!({})),
            &state,
            &viewer(),
        )
        .await;

    assert_eq!(
        subscribed.frames[0]["values"].as_array().map(Vec::len),
        Some(1)
    );
}

/// The client's provider state is fed by `subscribeServerConfig` alone — the
/// `refreshProviders` reply only tells the composer whether to retry. A
/// snapshot that never reached the stream would leave the menu empty.
#[tokio::test]
async fn a_resolved_cwd_reaches_an_open_config_stream() {
    let mut connection = connection();
    let state = state();
    connection
        .exchange(
            &request("1", "subscribeServerConfig", json!({})),
            &state,
            &viewer(),
        )
        .await;
    let refreshed = connection
        .exchange(
            &request(
                "2",
                "server.refreshProviders",
                json!({ "cwd": "/moatless/workspaces/ws-1" }),
            ),
            &state,
            &viewer(),
        )
        .await;

    let pushed = &refreshed.frames[1];
    assert_eq!(pushed["_tag"], "Chunk");
    assert_eq!(pushed["requestId"], "1");
    assert_eq!(pushed["values"][0]["type"], "providerStatuses");
    assert_eq!(
        pushed["values"][0]["payload"]["providers"][0]["workspaceSnapshots"][0]["skills"][0]["name"],
        "git-workflow"
    );
}

/// What the sidebar's tag filter reads: saved once, it comes back in the next
/// config a reload asks for, and an open config stream hears it at once.
#[tokio::test]
async fn saved_tag_hiding_reaches_the_config_stream_and_the_next_config() {
    let mut connection = connection();
    let state = state();
    connection
        .exchange(
            &request("1", "subscribeServerConfig", json!({})),
            &state,
            &viewer(),
        )
        .await;
    let saved = connection
        .exchange(
            &request(
                "2",
                "server.updateSettings",
                json!({ "patch": { "hideTaggedThreads": true, "hiddenThreadTags": [" private"] } }),
            ),
            &state,
            &viewer(),
        )
        .await;
    assert_eq!(saved.frames[0]["exit"]["_tag"], "Success");
    assert_eq!(
        saved.frames[0]["exit"]["value"]["hiddenThreadTags"],
        json!(["private"])
    );
    let pushed = &saved.frames[1];
    assert_eq!(pushed["requestId"], "1");
    assert_eq!(pushed["values"][0]["type"], "settingsUpdated");
    assert_eq!(
        pushed["values"][0]["payload"]["settings"]["hideTaggedThreads"],
        true
    );

    let reloaded = connection
        .exchange(
            &request("3", "server.getConfig", json!({})),
            &state,
            &viewer(),
        )
        .await;
    let settings = &reloaded.frames[0]["exit"]["value"]["settings"];
    assert_eq!(settings["hideTaggedThreads"], true);
    assert_eq!(settings["hiddenThreadTags"], json!(["private"]));
    assert_eq!(settings["providerInstances"]["pi"]["enabled"], true);
}

/// Every other setting belongs to the deployment, so a patch naming one saves
/// nothing, including the fields beside it this server does keep.
#[tokio::test]
async fn a_settings_patch_naming_a_deployment_setting_saves_nothing() {
    let mut connection = connection();
    let state = state();
    let refused = connection
        .exchange(
            &request(
                "1",
                "server.updateSettings",
                json!({ "patch": { "hideTaggedThreads": true, "enableAssistantStreaming": true } }),
            ),
            &state,
            &viewer(),
        )
        .await;
    let error = &refused.frames[0]["exit"]["cause"][0]["error"];
    assert_eq!(error["_tag"], "UnsupportedMethodError");
    assert!(
        error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("enableAssistantStreaming"),
        "{error}"
    );
    let read = connection
        .exchange(
            &request("2", "server.getConfig", json!({})),
            &state,
            &viewer(),
        )
        .await;
    assert!(
        read.frames[0]["exit"]["value"]["settings"]
            .get("hideTaggedThreads")
            .is_none()
    );
}

/// `hostPressure` reaches only a client that asked, whose union has the event.
#[tokio::test]
async fn sandbox_pressure_is_read_only_for_a_client_that_opted_in() {
    let state = state();
    for (input, listeners) in [(json!({}), 0), (json!({ "hostPressure": true }), 1)] {
        let mut session = session();
        session
            .handle_json(
                &request("1", "subscribeServerConfig", input.clone()),
                &state,
                &viewer(),
            )
            .await;

        assert_eq!(state.changes.pressure_listeners(), listeners, "{input}");
    }
}

/// A reconnecting client names the snapshot it holds, and is sent it again
/// only when something in it changed.
#[tokio::test]
async fn a_known_config_digest_is_answered_with_what_changed() {
    let state = state();
    let subscribe = async |digest: Option<&str>| {
        let mut input = json!({});
        if let Some(digest) = digest {
            input["knownConfigDigest"] = json!(digest);
        }
        let subscribed = session()
            .handle_json(
                &request("1", "subscribeServerConfig", input),
                &state,
                &viewer(),
            )
            .await;
        subscribed.frames[0]["values"][0].clone()
    };

    let first = subscribe(None).await;
    assert_eq!(first["type"], "snapshot");
    let digest = first["digest"].as_str().expect("a digest").to_string();

    let unchanged = subscribe(Some(&digest)).await;
    assert_eq!(unchanged["type"], "snapshotUnchanged");
    assert!(unchanged["serverTime"].is_string());
    let stamped = unchanged["providerCheckStamps"]
        .as_array()
        .expect("a stamp per provider");
    let providers = first["config"]["providers"].as_array().expect("providers");
    assert!(!providers.is_empty());
    assert_eq!(stamped.len(), providers.len());
    for (stamp, provider) in stamped.iter().zip(providers) {
        assert_eq!(stamp["instanceId"], provider["instanceId"]);
        assert!(stamp["checkedAt"].is_string());
    }

    assert_eq!(
        subscribe(Some("another build's digest")).await["type"],
        "snapshot"
    );

    let saved = connection()
        .exchange(
            &request(
                "2",
                "server.updateSettings",
                json!({ "patch": { "hiddenThreadTags": ["chore"] } }),
            ),
            &state,
            &viewer(),
        )
        .await;
    assert_eq!(saved.frames[0]["exit"]["_tag"], "Success");
    let changed = subscribe(Some(&digest)).await;
    assert_eq!(changed["type"], "snapshot");
    assert_ne!(changed["digest"], json!(digest));
    assert_eq!(
        changed["config"]["settings"]["hiddenThreadTags"],
        json!(["chore"])
    );
}

#[test]
fn a_config_digest_covers_everything_but_the_read_times() {
    let config = |time: &str, access: bool| {
        json!({
            "serverTime": time,
            "environment": { "capabilities": { "threadPinning": access } },
            "providers": [{ "instanceId": "codex", "checkedAt": time }]
        })
    };
    let digest = |config: serde_json::Value| {
        crate::rpc::config::snapshot_event(config, None)["digest"].clone()
    };
    let known = digest(config("now", true));
    assert_eq!(known, digest(config("later", true)));
    assert_ne!(known, digest(config("now", false)));

    let unchanged = crate::rpc::config::snapshot_event(config("later", true), known.as_str());
    assert_eq!(unchanged["serverTime"], "later");
    assert_eq!(
        unchanged["providerCheckStamps"],
        json!([{ "instanceId": "codex", "checkedAt": "later" }])
    );
}
