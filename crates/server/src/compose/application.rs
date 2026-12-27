//! Assemble application services over the process ports.

use crate::adapter_installations::AdapterInstallations;
use crate::agent_harness_access::{AgentHarnessAccess, ProviderCodexDeviceLogin};
use crate::compose::Ports;
use crate::sandbox::join::ConnectorSandboxJoiner;
use crate::sandbox::lifecycle::{Lifecycle, NotifyPort};
use crate::sandbox::preflight::{PreflightCredentials, RealGitHostValidator, RealPreflight};
use crate::state::AppState;
use moatless_core::config::Config;
use moatless_core::events::EventPublisher;
use moatless_identity::git_host_access::ProviderGitHostTokenValidator;
use moatless_loops::bindings::own_events::OwnEvents;
use moatless_loops::compose::{ExternalReplyInputs, OutboundSenderInputs, RoutingInputs};
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::sandbox::{PreflightPort, SandboxJoiner};
use moatless_tasks::action::service::{ActionPorts, Actions};
use moatless_tasks::compose::{TaskOperations, TaskWorkflowInputs};
use moatless_tasks::secret_request::service::SecretRequests;
use moatless_tasks::task_request::service::TaskRequests;
use sandbox_proto::client::SandboxConnector;
use std::sync::Arc;

impl AppState {
    /// Build `AppState` over the ports the composition root assembled.
    ///
    /// The services wired here need a runtime handle the composition root lacks
    /// — the sandbox connector and lifecycle handle — so they're assembled from
    /// `ports` rather than in it.
    #[expect(
        clippy::too_many_arguments,
        reason = "nine independent infrastructure handles — ports, config, \
                  lifecycle, connector, sandbox_notify, events, s3, \
                  adapter_installations and the declared Actions — each wired in from the composition \
                  root; bundling them behind a one-use struct only shuffles the \
                  same fields."
    )]
    pub fn new(
        ports: &Ports,
        config: Arc<Config>,
        lifecycle: Arc<Lifecycle>,
        connector: Arc<dyn SandboxConnector>,
        sandbox_notify: Arc<dyn NotifyPort>,
        events: Option<Arc<dyn EventPublisher>>,
        s3: Option<moatless_s3::S3Storage>,
        adapter_installations: Option<Arc<AdapterInstallations>>,
        declared_actions: crate::action_slack::ActionSetup,
    ) -> Self {
        let Ports {
            pool,
            tasks,
            task_reader,
            task_relations,
            task_repositories,
            task_graph,
            loop_graph,
            declared_loops,
            task_bindings,
            binding_directory,
            task_events,
            task_turns,
            turn_counter,
            messages,
            transcript,
            feedback,
            artifacts,
            memories,
            records,
            repositories,
            repository_reader,
            workspaces,
            workspace_catalog,
            workspace_resolver,
            skill_fetcher,
            plugin_sync,
            tags,
            tag_resolver,
            files,
            plugins,
            loops,
            loop_reader,
            adapter_connections,
            connection_routing,
            adapter_delivery,
            adapter_delivery_worker,
            message_buffer_worker,
            user_directory,
            credentials,
            harness_credentials,
            adapter_apps,
            secrets,
            task_secrets,
            github_apps,
            git_host_tokens,
            forgejo_instances,
            forgejo_access,
            source_control,
            token_verifier,
            ..
        } = ports.clone();

        // The concrete issuer is built once in `compose`; every consumer below
        // takes the port.
        let git_host_tokens: Arc<dyn GitHostTokenIssuer> = git_host_tokens;

        let adapters = adapter_installations
            .as_ref()
            .map(|installations| installations.adapters());

        let repository_branches = moatless_workspaces::compose::repository_branches(
            pool.clone(),
            git_host_tokens.clone(),
            source_control.clone(),
        );
        let credential_sync = task_graph.credential_sync(credentials.clone());

        let git_sync = moatless_workspaces::compose::git_sync(
            workspace_catalog.clone(),
            git_host_tokens.clone(),
            source_control.clone(),
        );

        let access_policies = Arc::new(config.access_policies.clone());
        let loop_sync = loop_graph.loop_sync(
            connection_routing.clone(),
            tag_resolver.clone(),
            workspace_resolver.clone(),
            git_host_tokens.clone(),
            source_control.clone(),
            moatless_loops::loops::sync::SyncDeclarations {
                activation: declared_loops,
                access_policies: access_policies.clone(),
            },
        );

        // One instance: its in-memory window only answers for what it recorded.
        let own_events = Arc::new(OwnEvents::new(transcript.clone(), adapters.clone()));

        let skills = moatless_workspaces::compose::skills(
            pool.clone(),
            workspace_catalog.clone(),
            git_host_tokens.clone(),
            skill_fetcher,
            plugin_sync.clone(),
            std::time::Duration::from_secs(config.skill.cache_ttl_secs),
        );

        // Wired once here so every task-creation path (HTTP, loops, adapters)
        // runs the same check, via the `PreflightPort` on `AppState` rather
        // than each caller reassembling it.
        let preflight: Arc<dyn PreflightPort> = Arc::new(RealPreflight::new(
            PreflightCredentials {
                git_host_tokens: git_host_tokens.clone(),
                users: user_directory.clone(),
                workspaces: workspace_resolver.clone(),
                credential_sync: credential_sync.clone(),
            },
            Arc::new(RealGitHostValidator {
                drivers: source_control.clone(),
            }),
            ports.sandbox_graph.sandbox_ingress(),
        ));

        let sandbox_joiner: Arc<dyn SandboxJoiner> =
            Arc::new(ConnectorSandboxJoiner::new(connector.clone()));

        // Durable admission is taken off the graph before `assemble` consumes
        // it; the relay `app.rs` spawns is composed from the same handle.
        let event_ingress = task_graph.event_ingress(events.clone());
        let task_accesses = task_graph.task_accesses();
        let turn_outputs = task_graph.turn_outputs();

        // The tasks band assembles its own workflow services over the stores it
        // owns; this process supplies the foreign ports they read.
        let TaskOperations {
            task_titles,
            task_creation,
            message_send,
            task_closer,
            task_presenter,
            task_fork,
            task_rewind,
            task_switch,
            harness_cooldowns,
            loop_failures,
            slash_commands,
        } = task_graph.assemble(TaskWorkflowInputs {
            repository_reader: repository_reader.clone(),
            workspace_resolver: workspace_resolver.clone(),
            user_display: user_directory.clone(),
            users: user_directory.clone(),
            task_bindings: binding_directory.clone(),
            sandbox: lifecycle.clone(),
            starter: lifecycle.clone(),
            joiner: sandbox_joiner,
            preflight: preflight.clone(),
            events: events.clone(),
            files: files.clone(),
            self_echo: own_events.clone(),
            config: config.clone(),
            access: Arc::new(crate::task_access::PolicyCompiler::from_ports(
                ports,
                config.clone(),
            )),
        });

        // Config-section ports, built once so a secret-bearing section is never
        // re-cloned per request. `config` still holds the whole tree for
        // unmigrated call sites.
        let auth_config = Arc::new(config.auth.clone());
        let codex_oauth_config = Arc::new(config.codex_oauth.clone());
        let secrets_config = Arc::new(config.secrets.clone());
        let s3_config = Arc::new(config.s3.clone());

        let git_host_access = moatless_identity::compose::git_host_access(
            pool.clone(),
            secrets.clone(),
            Arc::new(ProviderGitHostTokenValidator::new(
                config.github_api_base.clone(),
                config.http.github,
            )),
            config.auth.github_app_oauth().is_some(),
            config.auth.github_pats_disabled,
        );
        let sandbox_callers = ports.sandbox_callers.clone();
        let sandbox_accesses = crate::sandbox_access::SandboxAccesses::new(
            &config.sandbox.profiles,
            ports.sandbox_graph.sandbox_ingress(),
            workspace_resolver.clone(),
            task_accesses,
            Arc::new(crate::task_access::PolicyCompiler::from_ports(
                ports,
                config.clone(),
            )),
            ports.task_reader.clone(),
            transcript.clone(),
        )
        .gated(config.access_policies.declared());
        let source_control_policy = Arc::new(crate::source_control_policy::WorkspacePolicy::new(
            config.github_proxy_policy_mode,
            config.github_proxy_policy_defaults.clone(),
            workspace_resolver.clone(),
            workspace_catalog.clone(),
        ));
        let git_proxy = Arc::new(
            crate::git_proxy::GitProxy::new(
                sandbox_callers.clone(),
                workspace_resolver.clone(),
                repository_reader.clone(),
                user_directory.clone(),
                git_host_tokens.clone(),
                source_control_policy.clone(),
                config.http.git_proxy,
            )
            .with_forgejo_instances(forgejo_instances.clone())
            .with_drivers(source_control.clone())
            .with_own_events(own_events.clone())
            .with_push_watch(&config.github_api_base)
            .with_access(sandbox_accesses.clone()),
        );
        let github_proxy = Arc::new(
            crate::github_proxy::GitHubProxy::new(
                sandbox_callers.clone(),
                workspace_resolver.clone(),
                git_host_tokens.clone(),
                &config.github_api_base,
                crate::github_proxy::GITHUB_UPLOADS_BASE,
                source_control_policy.clone(),
                Arc::new(moatless_source_control_github::GithubPolicy),
                config.http.github_proxy,
            )
            .with_own_events(own_events.clone())
            .with_access(sandbox_accesses.clone()),
        );
        let forgejo_proxy = Arc::new(
            crate::forgejo_proxy::ForgejoProxy::new(
                sandbox_callers.clone(),
                workspace_resolver.clone(),
                git_host_tokens.clone(),
                source_control.clone(),
                source_control_policy.clone(),
                config.http.git_proxy,
            )
            .with_forgejo_instances(forgejo_instances.clone())
            .with_own_events(own_events.clone())
            .with_access(sandbox_accesses.clone()),
        );
        let task_secret_access = Arc::new(crate::task_secret_use::TaskSecretAccess::new(
            sandbox_callers.clone(),
            task_secrets.clone(),
            crate::stored_secret_use::StoredSecretAccess::new(
                secrets.clone(),
                workspace_resolver.clone(),
                config.sandbox.profiles.clone(),
                sandbox_accesses.clone().map(|accesses| {
                    accesses as Arc<dyn moatless_core::http_auth::SandboxAccessReader>
                }),
            ),
            task_turns.clone(),
            task_reader.clone(),
        ));
        let model_gateway = Arc::new(crate::model_gateway::ModelGateway::new(
            sandbox_callers,
            workspace_resolver.clone(),
            secrets.clone(),
            harness_credentials.clone(),
            credential_sync.clone(),
            config.model_gateway.clone(),
            crate::model_gateway::ProviderBases::default(),
            config.http.model_gateway,
        ));
        let agent_harness_access = Arc::new(AgentHarnessAccess::new(
            credentials.clone(),
            codex_oauth_config.clone(),
            Arc::new(ProviderCodexDeviceLogin::new(config.http.codex)),
            user_directory.clone(),
        ));

        // The wake port, implemented in sandbox-control. Built here because it
        // needs the lifecycle handle and the notify port — both of which the
        // composition root already assembled.
        let sandbox_waker: Arc<dyn moatless_ports::sandbox::SandboxWaker> =
            Arc::new(crate::sandbox::notify::SandboxWakeService::new(
                lifecycle.clone(),
                sandbox_notify.clone(),
            ));

        // The inbound-routing subgraph owns the ten ports it reads, so the
        // routing logic in `bindings/runtime.rs` names none of them through
        // `AppState`. The loops band supplies the Binding, Loop and receipt
        // stores; this process supplies the foreign ports.
        let loop_task_opener: Arc<dyn moatless_ports::task::TaskOpener> =
            Arc::new(moatless_loops::rooms::RoomOpeningTaskOpener::new(
                task_creation.clone(),
                adapter_delivery.clone(),
            ));
        let loop_turns: Arc<dyn moatless_ports::task::MessageAcceptor> =
            Arc::new(crate::agent_circuit::LoopTurnAcceptor::new(
                crate::event_handler::agent_fallback::FallbackPorts {
                    hub_available: config.model_gateway.hub_url.is_some(),
                    order: config.agent_fallback_order.clone(),
                    tasks: tasks.clone(),
                    loops: loops.clone(),
                    task_switch: task_switch.clone(),
                    message_send: message_send.clone(),
                    sandbox_waker: sandbox_waker.clone(),
                    secrets: secrets.clone(),
                    harness_credentials: harness_credentials.clone(),
                    credential_sync: credential_sync.clone(),
                    harness_cooldowns: harness_cooldowns.clone(),
                },
            ));
        let routing = loop_graph.routing(RoutingInputs {
            adapter_connections: connection_routing.clone(),
            own_events: own_events.clone(),
            tasks: task_reader.clone(),
            task_creation: loop_task_opener.clone(),
            message_send: loop_turns.clone(),
            sandbox_waker: sandbox_waker.clone(),
            adapters: adapters.clone(),
            message_buffer: config.message_buffer.clone(),
            adapter_task_visibility: config.adapter_task_visibility,
        });

        // Outbound reply delivery owns the ports its send path reads. The
        // `OutboundSender` is built here and handed to `ExternalReplyService`
        // (the OwnEvents/RoutingService pattern), so neither struct's
        // constructor takes more than the ports it holds and neither names
        // `AppState`.
        let outbound_sender = loop_graph.outbound_sender(OutboundSenderInputs {
            adapter_connections: connection_routing.clone(),
            tasks: task_reader.clone(),
            own_events: own_events.clone(),
            messages: transcript.clone(),
            task_turns: turn_counter.clone(),
            auth_config: auth_config.clone(),
            files: files.clone(),
            workspaces: workspace_resolver.clone(),
            users: user_directory.clone(),
        });
        let external_reply = loop_graph.external_reply(ExternalReplyInputs {
            adapters: adapters.clone(),
            adapter_connections: adapter_connections.clone(),
            connection_routing: connection_routing.clone(),
            messages: transcript.clone(),
            tasks: task_reader.clone(),
            own_events: own_events.clone(),
            task_turns: turn_counter.clone(),
            outbound: outbound_sender,
            notice_replies: Arc::new(moatless_tasks::artifact::notice_reply::NoticeReplies::new(
                tasks.clone(),
                artifacts.clone(),
            )),
        });

        let adapter_commands = Arc::new(crate::adapters::operations::AdapterCommands {
            adapter_connections: adapter_connections.clone(),
            adapters: adapters.clone(),
            task_reader: task_reader.clone(),
            files: files.clone(),
            external_reply: external_reply.clone(),
            task_bindings: task_bindings.clone(),
            users: user_directory.clone(),
            room_admission: adapter_delivery.clone(),
        });

        let secret_requests = Arc::new(SecretRequests::new(
            pool.clone(),
            tasks.clone(),
            secrets.clone(),
            task_secrets.clone(),
            message_send.clone(),
            sandbox_waker.clone(),
        ));
        let task_requests = Arc::new(TaskRequests::new(
            pool.clone(),
            tasks.clone(),
            message_send.clone(),
            sandbox_waker.clone(),
        ));
        let actions = Arc::new(Actions::new(
            pool.clone(),
            tasks.clone(),
            message_send.clone(),
            sandbox_waker.clone(),
            ActionPorts {
                loops: loop_graph.loop_provenance(repository_reader.clone()),
                executor: Arc::new(crate::action_executor::Executors {
                    lambda: moatless_aws_lambda::LambdaInvoker::default(),
                }),
                catalog: declared_actions.catalog,
                slack: declared_actions.slack.clone().map(|cards| {
                    moatless_tasks::action::service::SlackPorts {
                        notifier: Arc::new(crate::action_slack::SlackNotifier(cards)),
                        conversations: binding_directory.clone(),
                    }
                }),
            },
        ));
        let slack_answers = declared_actions.slack.map(|cards| {
            Arc::new(crate::action_slack::SlackAnswers {
                cards,
                actions: actions.clone(),
                users: user_directory.clone(),
            })
        });

        Self {
            adapter_commands,
            secret_requests,
            turn_outputs,
            task_requests,
            actions,
            slack_answers,
            tasks,
            task_reader,
            task_creation,
            loop_task_opener,
            task_fork,
            task_rewind,
            task_titles,
            task_switch,
            preflight,
            relation_recorder: task_relations.clone(),
            task_relations,
            task_repositories,
            task_bindings,
            binding_directory,
            adapter_connections,
            connection_routing,
            routing,
            external_reply,
            loops,
            loop_reader,
            messages,
            transcript,
            feedback,
            artifacts,
            memories,
            records,
            repositories,
            repository_branches,
            repository_reader,
            git_host_tokens,
            tags,
            tag_resolver,
            files,
            user_directory,
            credentials,
            harness_credentials,
            adapter_apps,
            secrets,
            task_events,
            event_ingress,
            task_turns,
            turn_counter,
            plugins,
            plugin_sync,
            workspaces,
            workspace_resolver,
            git_sync,
            loop_sync,
            message_send,
            loop_turns,
            harness_cooldowns,
            loop_failures,
            slash_commands,
            task_presenter,
            task_closer,
            skills,
            adapter_delivery,
            adapter_delivery_worker,
            message_buffer_worker,
            db: pool,
            config,
            auth_config,
            codex_oauth_config,
            secrets_config,
            s3_config,
            token_verifier,
            sandbox: lifecycle,
            sandbox_waker,
            events,
            s3,
            adapters,
            adapter_installations,
            github_apps,
            credential_sync,
            git_host_access,
            forgejo_access,
            forgejo_instances,
            source_control,
            git_proxy,
            github_proxy,
            forgejo_proxy,
            source_control_policy,
            model_gateway,
            access_policies,
            task_secret_access,
            agent_harness_access,
            own_events,
        }
    }
}

pub(crate) struct ApplicationAssembly {
    pub app_state: AppState,
    pub adapter_installations: Arc<AdapterInstallations>,
    pub sandbox_notify: Arc<dyn crate::sandbox::lifecycle::NotifyPort>,
    pub sandbox_member_registry: Arc<dyn crate::sandbox::lifecycle::MemberRegistryPort>,
}

pub(crate) fn build(
    config: &Config,
    ports: &Ports,
    lifecycle: Arc<Lifecycle>,
    connector: Arc<dyn SandboxConnector>,
    events: Arc<dyn EventPublisher>,
    s3: Option<moatless_s3::S3Storage>,
    declared_actions: crate::action_slack::ActionSetup,
) -> ApplicationAssembly {
    let adapter_installations = Arc::new(AdapterInstallations::install(config, ports));
    let events = Some(events);
    let sandbox_notify: Arc<dyn crate::sandbox::lifecycle::NotifyPort> = Arc::new(
        crate::sandbox::lifecycle::GrpcNotify::new(connector.clone()),
    );
    let sandbox_member_registry: Arc<dyn crate::sandbox::lifecycle::MemberRegistryPort> = Arc::new(
        crate::sandbox::lifecycle::GrpcMemberRegistry::new(connector.clone()),
    );
    let app_state = AppState::new(
        ports,
        Arc::new(config.clone()),
        lifecycle,
        connector.clone(),
        sandbox_notify.clone(),
        events,
        s3,
        Some(adapter_installations.clone()),
        declared_actions,
    );
    ApplicationAssembly {
        app_state,
        adapter_installations,
        sandbox_notify,
        sandbox_member_registry,
    }
}
