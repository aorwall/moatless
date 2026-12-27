//! The subscriptions this connection owns, and the one attach stream.
//!
//! A method here holds the frame loop; see `docs/deferred-changes.md`.

use super::sandbox::SandboxStatusInput;
use crate::authentication::viewer_scope;
use crate::config::T3_ENVIRONMENT_LABEL;
use crate::host_pressure::watch_pressure;
use crate::local_servers;
use crate::local_servers::DiscoverInput;
use crate::oauth::Scope;
use crate::projection::ShellDeltas;
use crate::projection::ShellItems;
use crate::projection::ShellWire;
use crate::prompt_suggestion;
use crate::prompt_suggestion::PromptSuggestionInput;
use crate::rpc::config::descriptor;
use crate::rpc::config::server_config;
use crate::rpc::config::snapshot_event;
use crate::rpc::config::sources_event;
use crate::rpc::envelope::failure_exit;
use crate::rpc::errors::sandbox_failure_exit;
use crate::rpc::errors::shell_failure_exit;
use crate::rpc::errors::terminal_failure_exit;
use crate::rpc::session::ProtocolSession;
use crate::rpc::table::MethodTable;
use crate::rpc::table::Request;
use crate::rpc::watch;
use crate::sandbox;
use crate::snapshots::ShellOmissions;
use crate::snapshots::workspace_cwd;
use crate::subscriptions::OrchestrationV2SubscribeShellInput;
use crate::subscriptions::shell_subscription;
use crate::terminal;
use crate::terminal::TerminalInput;
use crate::usage_limit_sources::UsageLimitSources;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;
use serde_json::json;

pub(super) fn stream_methods() -> MethodTable {
    MethodTable::new()
        .stream(
            "subscribeDiscoveredLocalServers",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.subscribe_discovered_local_servers(request)),
        )
        .stream(
            "orchestration.subscribeShell",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.orchestration_subscribe_shell(request)),
        )
        .stream(
            "orchestration.subscribePromptSuggestion",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.orchestration_subscribe_prompt_suggestion(request)),
        )
        .stream(
            "pullRequests.subscribeRefreshes",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.pull_requests_subscribe_refreshes(request)),
        )
        .stream(
            "pullRequests.subscribeLinkedThreadRefreshes",
            Scope::OrchestrationRead,
            |session, request| {
                Box::pin(session.pull_requests_subscribe_linked_thread_refreshes(request))
            },
        )
        .stream(
            "sandbox.subscribeDetail",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.sandbox_subscribe_detail(request)),
        )
        .stream(
            "sandbox.subscribeStatus",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.sandbox_subscribe_status(request)),
        )
        .stream(
            "subscribeAuthAccess",
            Scope::AccessRead,
            |session, request| Box::pin(session.subscribe_auth_access(request)),
        )
        .stream(
            "subscribePreviewEvents",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.subscribe_preview_events(request)),
        )
        .stream(
            "subscribeServerConfig",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.subscribe_server_config(request)),
        )
        .stream(
            "subscribeServerLifecycle",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.subscribe_server_lifecycle(request)),
        )
        .stream(
            "subscribeTerminalMetadata",
            Scope::TerminalRead,
            |session, request| Box::pin(session.subscribe_terminal_metadata(request)),
        )
        .stream(
            "subscribeWorktreeSetup",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.subscribe_worktree_setup(request)),
        )
        .stream(
            "subscribeVcsStatus",
            Scope::OrchestrationRead,
            |session, request| Box::pin(session.subscribe_vcs_status(request)),
        )
        .stream(
            "terminal.observe",
            Scope::TerminalRead,
            |session, request| Box::pin(session.terminal_observe(request)),
        )
}

/// The `subscribeServerConfig` input, of the opt-ins this backend reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServerConfigSubscriptionInput {
    usage_limit_sources: Option<bool>,
    host_pressure: Option<bool>,
    /// The `digest` of the snapshot this client still holds.
    known_config_digest: Option<String>,
}

/// The contract's `VcsStatusSubscriptionInput`, of the fields this backend
/// reads.
#[derive(Deserialize)]
pub(super) struct VcsStatusSubscriptionInput {
    cwd: Option<String>,
}

impl ProtocolSession {
    /// One Thread's running Script servers; see [`local_servers::watch`].
    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn subscribe_discovered_local_servers(
        &mut self,
        request: Request<DiscoverInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            payload,
            state,
            identity,
            ..
        } = request;
        let Some(task_id) = payload.thread_id else {
            return self
                .streams
                .start(&id, Some(vec![local_servers::empty_list()]));
        };
        let viewer = viewer_scope(&identity);
        let scripts = state.scripts.clone();
        let sandboxes = state.sandboxes.clone();
        self.streams.start_produced(&id, None, move |sink| {
            local_servers::watch(sink, scripts, sandboxes, viewer, task_id)
        })
    }

    /// One Task's newest prompt suggestion; see [`prompt_suggestion::watch`].
    pub(super) async fn orchestration_subscribe_prompt_suggestion(
        &mut self,
        request: Request<PromptSuggestionInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            payload: PromptSuggestionInput { thread_id: task_id },
            state,
            identity,
            ..
        } = request;
        let viewer = viewer_scope(&identity);
        // Watched before the seed read, so a suggestion landing between them
        // still wakes the stream.
        let signals = state.changes.thread(&task_id);
        let conversations = state.reads.conversations();
        let seeded = match conversations.can_read_conversation(&viewer, &task_id).await {
            Ok(true) => prompt_suggestion::current(conversations, &task_id).await,
            Ok(false) => return vec![failure_exit(&id, "Conversation not found")],
            Err(error) => Err(error),
        };
        let seeded = match seeded {
            Ok(seeded) => seeded,
            Err(error) => {
                tracing::error!(%error, %task_id, "Failed to read the prompt suggestion");
                return vec![failure_exit(&id, "Failed to read the prompt suggestion")];
            }
        };
        let reads = state.reads.clone();
        self.streams
            .start_produced(&id, Some(vec![seeded.clone()]), move |sink| {
                prompt_suggestion::watch(sink, reads, viewer, task_id, signals, seeded)
            })
    }

    pub(super) async fn terminal_observe(&mut self, request: Request<TerminalInput>) -> Vec<Value> {
        let Request {
            id,
            payload,
            state,
            identity,
            ..
        } = request;
        let viewer = viewer_scope(&identity);
        let stream = match terminal::observe(
            state.reads.conversations(),
            state.sandboxes.as_ref(),
            &viewer,
            &payload,
        )
        .await
        {
            Ok(stream) => stream,
            Err(error) => return vec![terminal_failure_exit(&id, &payload, &error, &identity)],
        };
        let terminal = state.terminal.clone();
        self.streams.start_produced(&id, None, move |sink| {
            terminal::forward_attach_stream(stream, terminal, sink)
        })
    }

    pub(super) async fn sandbox_subscribe_status(
        &mut self,
        request: Request<SandboxStatusInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            tag,
            scope,
            payload: SandboxStatusInput { thread_id: task_id },
            state,
            identity,
            ..
        } = request;
        let viewer = viewer_scope(&identity);
        // Seed from the same read the poller makes, so the indicator has a
        // status before the first interval elapses rather than after it.
        let seeded = match sandbox::status(&state.sandbox, &viewer, &task_id).await {
            Ok(status) => status,
            Err(error) => return vec![sandbox_failure_exit(&id, scope, tag, &error, &identity)],
        };
        let sandbox = state.sandbox.clone();
        self.streams
            .start_produced(&id, Some(vec![seeded.clone()]), move |sink| {
                sandbox::watch_status(sink, scope, sandbox, viewer, task_id, seeded)
            })
    }

    pub(super) async fn sandbox_subscribe_detail(
        &mut self,
        request: Request<SandboxStatusInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            tag,
            scope,
            payload: SandboxStatusInput { thread_id: task_id },
            state,
            identity,
            ..
        } = request;
        let viewer = viewer_scope(&identity);
        // Seeded for the same reason `sandbox.subscribeStatus` is, and the more
        // so: this subscription's interval is five times as long.
        let seeded = match sandbox::detail(&state.sandbox, &viewer, &task_id).await {
            Ok(detail) => detail,
            Err(error) => return vec![sandbox_failure_exit(&id, scope, tag, &error, &identity)],
        };
        let sandbox = state.sandbox.clone();
        self.streams
            .start_produced(&id, Some(vec![seeded.clone()]), move |sink| {
                sandbox::watch_detail(sink, scope, sandbox, viewer, task_id, seeded)
            })
    }

    /// A Task's Sandbox start as worktree setup progress; see
    /// [`crate::sandbox_setup`].
    pub(super) async fn subscribe_worktree_setup(
        &mut self,
        request: Request<SandboxStatusInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            tag,
            scope,
            payload: SandboxStatusInput { thread_id: task_id },
            state,
            identity,
            ..
        } = request;
        let viewer = viewer_scope(&identity);
        let seeded = match sandbox::setup(&state.sandbox, &viewer, &task_id).await {
            Ok(setup) => setup,
            Err(error) => return vec![sandbox_failure_exit(&id, scope, tag, &error, &identity)],
        };
        let sandbox = state.sandbox.clone();
        self.streams
            .start_produced(&id, Some(vec![seeded.clone()]), move |sink| {
                sandbox::watch_setup(sink, scope, sandbox, viewer, task_id, seeded)
            })
    }

    pub(super) async fn orchestration_subscribe_shell(
        &mut self,
        request: Request<OrchestrationV2SubscribeShellInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            payload,
            state,
            identity,
            ..
        } = request;
        let viewer = viewer_scope(&identity);
        let subscription = shell_subscription(
            &state.reads,
            &state.model_defaults,
            &viewer,
            &state.environment,
            payload.after_sequence,
            ShellOmissions {
                older_settled: payload.omit_older_settled,
            },
        );
        let subscription = match state.reads.poll_gate().run(subscription).await {
            Ok(subscription) => subscription,
            Err(error) => return vec![shell_failure_exit(&id, &error, &identity)],
        };
        // Both halves come from `shell_subscription`: the items to send, and a
        // feed that already knows what sending them leaves the client holding.
        let mut items = ShellItems {
            wire: ShellWire {
                compact: payload.compact_shell,
                intern_ids: payload.compact_ids,
            },
            deltas: payload.accept_shell_deltas.then(ShellDeltas::default),
        };
        let mut values = subscription.values;
        values.iter_mut().for_each(|value| items.stream_item(value));
        if payload.request_completion_marker.unwrap_or(false) {
            // Last, after the snapshot or catch-up and before live events —
            // the contract's required order. The client reads it as
            // permission to stop rendering itself as synchronizing.
            values.push(json!({ "kind": "synchronized" }));
        }
        let reads = state.reads.clone();
        let model_defaults = state.model_defaults.clone();
        let listing = state.changes.listing();
        self.streams.start_produced(&id, Some(values), move |sink| {
            watch::watch_shell(
                sink,
                subscription.feed,
                reads,
                model_defaults,
                viewer,
                listing,
                items,
            )
        })
    }

    pub(super) async fn subscribe_server_config(
        &mut self,
        request: Request<ServerConfigSubscriptionInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            payload,
            state,
            identity,
            shared,
            ..
        } = request;
        let config =
            server_config(&state, &identity, &shared.workspace_snapshots.published()).await;
        let snapshot = snapshot_event(config, payload.known_config_digest.as_deref());
        // A client that did not ask for an event decodes the stream against a
        // union without it and dies on one, so each opt-in gates its whole
        // producer rather than only the first frame.
        let sources = (state.rpc.usage_limit_sources
            && payload.usage_limit_sources.unwrap_or(false))
        .then(|| state.usage_limit_sources.clone());
        let pressure = payload.host_pressure.unwrap_or(false);
        let mut values = vec![snapshot];
        // Subscribed before the snapshot, so a set published between the two
        // is delivered.
        let changes = sources.as_ref().map(UsageLimitSources::subscribe);
        if let Some(sources) = &sources {
            values.push(sources_event(sources.snapshot().await));
        }
        let started = if changes.is_some() || pressure {
            let viewer = viewer_scope(&identity);
            let reads = state.reads.clone();
            let pressured = state.changes.pressured();
            let listing = state.changes.listing();
            self.streams
                .start_produced(&id, Some(values), move |sink| async move {
                    let quota = async {
                        if let Some(changes) = changes {
                            watch::watch_usage_limit_sources(sink.clone(), changes).await;
                        }
                    };
                    let pressure = async {
                        if pressure {
                            watch_pressure(sink.clone(), reads, viewer, pressured, listing).await;
                        }
                    };
                    tokio::join!(quota, pressure);
                    Ok(())
                })
        } else {
            self.streams.start(&id, Some(values))
        };
        if self.streams.contains(id.as_str()) {
            shared.config_stream.open(&id);
        }
        started
    }

    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn subscribe_server_lifecycle(
        &mut self,
        request: Request<IgnoredAny>,
    ) -> Vec<Value> {
        self.streams.start(
            &request.id,
            Some(vec![json!({
                "version": 1,
                "sequence": 1,
                "type": "welcome",
                "payload": {
                    "environment": descriptor(&request.state.rpc),
                    "cwd": "/moatless",
                    "projectName": T3_ENVIRONMENT_LABEL
                }
            })]),
        )
    }

    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn subscribe_auth_access(
        &mut self,
        request: Request<IgnoredAny>,
    ) -> Vec<Value> {
        let pairing = request.state.pairing.clone();
        let changes = request.state.access_changes.clone();
        let user_id = request.identity.user_id.to_string();
        self.streams.start_produced(&request.id, None, move |sink| {
            crate::access::watch_access(sink, pairing, changes, user_id)
        })
    }

    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn pull_requests_subscribe_refreshes(
        &mut self,
        request: Request<IgnoredAny>,
    ) -> Vec<Value> {
        let changes = request.state.changes.pull_requests();
        self.streams.start_produced(&request.id, None, move |sink| {
            watch::watch_pull_request_refreshes(sink, changes)
        })
    }

    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn pull_requests_subscribe_linked_thread_refreshes(
        &mut self,
        request: Request<IgnoredAny>,
    ) -> Vec<Value> {
        let links = request.state.changes.pull_request_links();
        let listing = request.state.changes.listing();
        self.streams.start_produced(&request.id, None, move |sink| {
            watch::watch_linked_thread_refreshes(sink, links, listing)
        })
    }

    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn subscribe_preview_events(
        &mut self,
        request: Request<IgnoredAny>,
    ) -> Vec<Value> {
        let preview = request.state.preview.clone();
        let viewer = viewer_scope(&request.identity);
        self.streams.start_produced(&request.id, None, move |sink| {
            watch::watch_preview_events(sink, preview, viewer)
        })
    }

    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn subscribe_terminal_metadata(
        &mut self,
        request: Request<IgnoredAny>,
    ) -> Vec<Value> {
        let hub = request.state.terminal.clone();
        let tasks = request.state.reads.tasks_arc();
        let viewer = viewer_scope(&request.identity);
        self.streams.start_produced(&request.id, None, move |sink| {
            watch::watch_terminal_metadata(sink, hub, tasks, viewer)
        })
    }

    #[expect(
        clippy::unused_async,
        reason = "the dispatch table boxes every handler as a future"
    )]
    pub(super) async fn subscribe_vcs_status(
        &mut self,
        request: Request<VcsStatusSubscriptionInput>,
    ) -> Vec<Value> {
        let Request {
            id,
            payload,
            state,
            identity,
            ..
        } = request;
        // A `cwd` this surface does not address is not a failure here: the
        // client opens this subscription for every thread it shows, including
        // ones with no sandbox, and a stream that says nothing is what "there is
        // no repository to report on" looks like.
        let Some(cwd) = workspace_cwd(payload.cwd.as_deref()) else {
            return self.streams.start(&id, None);
        };
        let reads = state.reads.clone();
        let sandboxes = state.sandboxes.clone();
        let pull_requests = state.pull_requests.clone();
        let viewer = viewer_scope(&identity);
        self.streams.start_produced(&id, None, move |sink| {
            watch::watch_vcs_status(sink, cwd, reads, sandboxes, pull_requests, viewer)
        })
    }
}
