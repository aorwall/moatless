//! Process installation seam for the built-in external Adapters.
//!
//! The backend chooses the concrete Adapters. Each private installation below
//! keeps construction, capability registration, durable-delivery wiring, and
//! concrete handler access together. The loops-band registry receives only
//! capability trait objects and Adapter crates remain independent of
//! [`AppState`].

use std::sync::Arc;

use crate::adapters::inbound_delivery::InboundMessageHandler;
use crate::adapters::inbound_files::InboundFiles;
use crate::adapters::providers::github_pr::adapter::GithubPrAdapter;
use crate::adapters::providers::github_pr::check_run_trigger::{
    TriggerWorkspace, TriggerWorkspaceRequest, TriggerWorkspaces,
};
use crate::adapters::providers::linear::active_turns::ActiveLinearTurns;
use crate::adapters::providers::linear::adapter::LinearAdapter;
use crate::adapters::providers::slack::adapter::SlackAdapter;
use crate::compose::Ports;
use crate::state::AppState;
use moatless_adapter_model::delivery::AdapterDeliveryHandlers;
use moatless_adapter_model::registry::Adapters;
use moatless_adapter_pull_request::reconcile::PullRequestReconciler;
use moatless_adapter_pull_request::router::PullRequestRouter;
use moatless_adapter_pull_request::webhook::{DriverWebhookHandler, DriverWebhookIngress};
use moatless_core::config::Config;
use moatless_loops::adapters::events::TaskEventSubscribers;
use moatless_types::store::StoreError;

/// The external Adapters installed in one backend process.
///
/// Production installs all three unconditionally, since credentials and
/// transport are resolved per workspace; a process without database ports
/// carries none.
pub struct AdapterInstallations {
    adapters: Arc<Adapters>,
    slack: SlackInstallation,
    github_pr: GithubPrInstallation,
    linear: LinearInstallation,
}

impl AdapterInstallations {
    /// Install every built-in Adapter over the canonical process ports.
    pub fn install(config: &Config, ports: &Ports) -> Self {
        let mut adapters = Adapters::new();
        let runtime_config = Arc::new(config.clone());

        let slack = SlackInstallation::install(runtime_config.clone(), ports, &mut adapters);
        let github_pr = GithubPrInstallation::install(config, ports, &mut adapters);
        let linear = LinearInstallation::install(runtime_config, ports, &mut adapters);

        Self {
            adapters: Arc::new(adapters),
            slack,
            github_pr,
            linear,
        }
    }

    /// The capability-only registry consumed below the server band.
    pub fn adapters(&self) -> Arc<Adapters> {
        self.adapters.clone()
    }

    /// Build the complete durable-delivery handler set for this installation.
    ///
    /// Assembled only after `AppState`, since GitHub PR and Linear need routing
    /// services that consume the capability registry — this avoids an Adapter
    /// retaining the aggregate that contains it.
    pub fn delivery_handlers(&self, state: &AppState) -> AdapterDeliveryHandlers {
        let mut handlers = AdapterDeliveryHandlers::new();
        self.slack.register_delivery(&mut handlers, state);
        self.github_pr.register_delivery(&mut handlers, state);
        self.linear.register_delivery(&mut handlers, state);
        if let Some(adapters) = &state.adapters {
            handlers.register(
                moatless_loops::rooms::ROOM_OPEN_KIND,
                Arc::new(moatless_loops::rooms::TaskRooms::new(
                    adapters.clone(),
                    state.connection_routing.clone(),
                    state.task_bindings.clone(),
                    state.user_directory.clone(),
                    &state.auth_config.frontend_url,
                )),
            );
        }
        handlers
    }

    /// Build the set of Adapters that react to a task's own event stream.
    ///
    /// Assembled after `AppState` for the same reason as
    /// [`delivery_handlers`](Self::delivery_handlers): the reactions read
    /// process ports the aggregate owns.
    pub fn event_subscribers(&self, state: &AppState) -> TaskEventSubscribers {
        let mut subscribers = TaskEventSubscribers::new();
        self.linear.subscribe_events(&mut subscribers, state);
        subscribers
    }

    /// Concrete Slack Adapter for Slack-specific HTTP handlers.
    pub fn slack(&self) -> Arc<SlackAdapter> {
        self.slack.adapter.clone()
    }

    /// Concrete GitHub PR Adapter for GitHub-specific handlers.
    pub fn github_pr(&self) -> Arc<GithubPrAdapter> {
        self.github_pr.adapter.clone()
    }

    /// The webhook ingress of every provider whose driver reads its webhooks.
    pub fn driver_webhooks(&self) -> Arc<DriverWebhookIngress> {
        self.github_pr.driver_webhooks.clone()
    }

    /// The reconciliation poll over every watched pull request binding.
    pub fn pull_request_reconciler(&self, state: &AppState) -> PullRequestReconciler {
        PullRequestReconciler::new(
            self.github_pr.shared_router(state),
            self.github_pr.drivers.clone(),
            state.auth_config.frontend_url.clone(),
        )
    }

    /// Concrete Linear Adapter for Linear-specific handlers.
    pub fn linear(&self) -> Arc<LinearAdapter> {
        self.linear.adapter.clone()
    }
}

struct SlackInstallation {
    adapter: Arc<SlackAdapter>,
}

impl SlackInstallation {
    fn install(config: Arc<Config>, ports: &Ports, adapters: &mut Adapters) -> Self {
        let adapter = Arc::new(SlackAdapter::from_db(
            &config,
            ports.adapter_apps.clone(),
            ports.user_directory.clone(),
        ));
        adapter.clone().register_into(adapters);
        tracing::info!("Slack Adapter installed");
        Self { adapter }
    }

    /// Slack's messages share files, so its handler stores them before routing.
    fn register_delivery(&self, handlers: &mut AdapterDeliveryHandlers, state: &AppState) {
        use crate::adapters::providers::slack::delivery;
        let files = InboundFiles::new(self.adapter.clone(), state.files.clone());
        handlers.register(
            delivery::INBOUND_MESSAGE,
            Arc::new(
                InboundMessageHandler::new(delivery::ADAPTER, state.routing.clone())
                    .with_files(Arc::new(files)),
            ),
        );
    }
}

struct GithubPrInstallation {
    adapter: Arc<GithubPrAdapter>,
    connector: Arc<moatless_loops::loops::firing::listen::Connector>,
    drivers: Arc<moatless_source_control::SourceControlDrivers>,
    driver_webhooks: Arc<DriverWebhookIngress>,
}

impl GithubPrInstallation {
    fn install(config: &Config, ports: &Ports, adapters: &mut Adapters) -> Self {
        let adapter = Arc::new(
            GithubPrAdapter::new(
                config.github_pr.webhook_secret.clone(),
                config.auth.frontend_url.clone(),
                config.github_api_base.clone(),
                ports.git_host_tokens.clone(),
                config.http.github,
            )
            .with_sender_gate(
                config.github_pr.sender_gate,
                config.github_pr.allowed_senders.clone(),
            )
            .with_ingress_ports(
                ports.connection_routing.clone(),
                ports.loop_reader.clone(),
                ports.task_bindings.clone(),
                ports.user_directory.clone(),
                ports.adapter_delivery.clone(),
            ),
        );
        adapter
            .clone()
            .register_into(ports.source_control.clone(), adapters);
        tracing::info!("Pull request Adapter installed");
        let connector = Arc::new(
            ports
                .loop_graph
                .connector(Some(adapter.clone()), ports.connection_routing.clone()),
        );
        let driver_webhooks = Arc::new(DriverWebhookIngress::new(
            ports.connection_routing.clone(),
            ports.source_control.clone(),
            ports.adapter_delivery.clone(),
        ));
        Self {
            adapter,
            connector,
            drivers: ports.source_control.clone(),
            driver_webhooks,
        }
    }

    fn shared_router(&self, state: &AppState) -> Arc<PullRequestRouter> {
        Arc::new(PullRequestRouter::new(
            state.connection_routing.clone(),
            state.loop_reader.clone(),
            state.task_bindings.clone(),
            state.user_directory.clone(),
            state.routing.clone(),
            state.relation_recorder.clone(),
            state.task_reader.clone(),
            state.loop_task_opener.clone(),
            state.loop_turns.clone(),
            state.task_closer.clone(),
            Some(self.adapter.clone()),
        ))
    }

    fn register_delivery(&self, handlers: &mut AdapterDeliveryHandlers, state: &AppState) {
        let shared = self.shared_router(state);
        let router = Arc::new(
            crate::adapters::providers::github_pr::router::GithubPrInboundRouter::new(
                shared.clone(),
                Arc::new(ProvisionedWorkspaces {
                    workspaces: state.workspaces.clone(),
                    repositories: state.repositories.clone(),
                    git_sync: state.git_sync.clone(),
                    pool: state.db.clone(),
                }),
                Some(self.adapter.clone()),
            ),
        );
        crate::adapters::providers::github_pr::delivery::register(handlers, router);
        handlers.register(
            moatless_adapter_pull_request::webhook::DRIVER_WEBHOOK,
            Arc::new(DriverWebhookHandler::new(
                shared,
                self.drivers.clone(),
                state.auth_config.frontend_url.clone(),
            )),
        );
    }
}

struct LinearInstallation {
    adapter: Arc<LinearAdapter>,
    oauth: Arc<moatless_adapter_linear::installation::Installation>,
    /// Shared by the inbound router (which opens a turn) and the event
    /// subscriber (which reads and closes it).
    active_turns: Arc<ActiveLinearTurns>,
}

impl LinearInstallation {
    fn install(config: Arc<Config>, ports: &Ports, adapters: &mut Adapters) -> Self {
        let oauth = Arc::new(moatless_adapter_linear::installation::Installation::new(
            config.clone(),
            ports.connection_routing.clone(),
            ports.harness_credentials.clone(),
        ));
        let adapter = Arc::new(
            LinearAdapter::from_db(
                config,
                ports.harness_credentials.clone(),
                ports.adapter_apps.clone(),
            )
            .with_tasks(ports.task_reader.clone())
            .with_ingress_ports(
                ports.connection_routing.clone(),
                ports.adapter_connections.clone(),
                ports.loop_reader.clone(),
                ports.adapter_delivery.clone(),
            ),
        );
        adapter.clone().register_into(adapters);
        tracing::info!("Linear Adapter installed");
        Self {
            adapter,
            oauth,
            active_turns: Arc::new(ActiveLinearTurns::new()),
        }
    }

    fn register_delivery(&self, handlers: &mut AdapterDeliveryHandlers, state: &AppState) {
        let router = Arc::new(
            crate::adapters::providers::linear::delivery::LinearInboundRouter::new(
                state.connection_routing.clone(),
                state.harness_credentials.clone(),
                state.config.clone(),
                state.adapter_apps.clone(),
                state.loop_reader.clone(),
                state.task_bindings.clone(),
                state.task_reader.clone(),
                state.loop_task_opener.clone(),
                state.relation_recorder.clone(),
                state.loop_turns.clone(),
                state.sandbox_waker.clone(),
                state.task_closer.clone(),
                self.active_turns.clone(),
                state.routing.clone(),
                state.user_directory.clone(),
            ),
        );
        crate::adapters::providers::linear::delivery::register(handlers, router);
    }

    fn subscribe_events(&self, subscribers: &mut TaskEventSubscribers, state: &AppState) {
        crate::adapters::providers::linear::event_subscriber::subscribe(
            subscribers,
            Arc::new(
                crate::adapters::providers::linear::event_subscriber::LinearEventSubscriber::new(
                    state.harness_credentials.clone(),
                    state.task_bindings.clone(),
                    state.connection_routing.clone(),
                    state.config.clone(),
                    state.adapter_apps.clone(),
                    state.transcript.clone(),
                    state.task_reader.clone(),
                    self.active_turns.clone(),
                ),
            ),
        );
    }
}

impl AdapterInstallations {
    pub(crate) fn github_connector(&self) -> Arc<moatless_loops::loops::firing::listen::Connector> {
        self.github_pr.connector.clone()
    }
    pub(crate) fn linear_installation(
        &self,
    ) -> Arc<moatless_adapter_linear::installation::Installation> {
        self.linear.oauth.clone()
    }
}

/// [`TriggerWorkspaces`] over the Workspace band's provisioning.
struct ProvisionedWorkspaces {
    workspaces: Arc<moatless_workspaces::workspace::Workspaces>,
    repositories: Arc<moatless_workspaces::repository::operations::Repositories>,
    git_sync: Arc<moatless_workspaces::workspace::git_sync::GitSyncService>,
    pool: moatless_core::db::DbPool,
}

#[async_trait::async_trait]
impl TriggerWorkspaces for ProvisionedWorkspaces {
    async fn workspace_for(
        &self,
        request: &TriggerWorkspaceRequest,
    ) -> Result<TriggerWorkspace, StoreError> {
        use moatless_workspaces::workspace::provision::{
            ProvisionError, ProvisionRequest, ProvisionStores, Provisioned, provision_workspace,
        };
        // Only an administrator creates or syncs a Loop, so its creator may
        // register the global repository and Workspace this makes.
        let ctx = moatless_types::access_control::ScopeContext::admin(&request.acting_user_id);
        let outcome = provision_workspace(
            &ProvisionStores {
                workspaces: &self.workspaces,
                repositories: &self.repositories,
                git_sync: &self.git_sync,
                pool: &self.pool,
            },
            &ctx,
            &ProvisionRequest {
                owner: request.owner.clone(),
                repo: request.repo.clone(),
                default_branch: request.default_branch.clone(),
                description: request.description.clone(),
                template: request.template.clone(),
                preferred_workspace_id: Some(request.loop_workspace_id.clone()),
            },
        )
        .await;
        match outcome {
            Ok(Provisioned::Workspace(id)) => Ok(TriggerWorkspace::Found(id)),
            Ok(Provisioned::RepositoryDeleted) => Ok(TriggerWorkspace::Skipped(
                "the repository was deleted".to_string(),
            )),
            Ok(Provisioned::NoTemplate) => Ok(TriggerWorkspace::Skipped(
                "no workspace holds the repository and the loop sets no \
                 provision.workspace_template"
                    .to_string(),
            )),
            Err(error @ ProvisionError::NoWorkspace(_)) => {
                Ok(TriggerWorkspace::Skipped(error.to_string()))
            }
            Err(error) => Err(StoreError::with_source(
                format!(
                    "provision a workspace for {}/{}",
                    request.owner, request.repo
                ),
                error,
            )),
        }
    }
}
