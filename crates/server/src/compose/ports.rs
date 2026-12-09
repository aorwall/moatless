//! The composition root.
//!
//! [`compose`] answers "given process configuration, what ports exist", and is
//! where the ports a process holds are constructed. A caller that receives
//! [`Ports`] takes the ports it needs rather than a pool and a `Pg*Dao`
//! constructor. Holding a [`DbPool`] is a separate question — raw-pool services
//! keep their own and are unaffected.

use std::sync::Arc;

use moatless_adapter_model::connections::{AdapterConnections, ConnectionRouting};
use moatless_adapter_model::loops::LoopReader;
use moatless_core::config::Config;
use moatless_core::db::DbPool;
use moatless_core::file_storage::Files;
use moatless_identity::auth::github::registry::GitHubAppRegistry;
use moatless_identity::auth::github::service::GitHubAppService;
use moatless_identity::auth::pairing::DevicePairing;
use moatless_identity::credentials::CredentialService;
use moatless_identity::forgejo::{ForgejoAccess, ForgejoInstances};
use moatless_identity::git_host_tokens::GitHostTokens;
use moatless_identity::secret::audit::SecretAudit;
use moatless_identity::secret::service::LocalEnvelopeSecretCipher;
use moatless_identity::secret::service::SecretService;
use moatless_loops::bindings::operations::Bindings;
use moatless_loops::bindings::ports::BindingDirectory;
use moatless_loops::compose::LoopGraph;
use moatless_loops::loops::operations::Loops;
use moatless_sandbox_control::compose::SandboxGraph;
use moatless_tasks::artifact::operations::Artifacts;
use moatless_tasks::collection::operations::Records;
use moatless_tasks::compose::TaskGraph;
use moatless_tasks::feedback::operations::FeedbackNotes;
use moatless_tasks::memory::operations::Memories;
use moatless_tasks::message::operations::Messages;
use moatless_tasks::tag::operations::Tags;
use moatless_tasks::task::fork::TaskForks;
use moatless_tasks::task::operations::TaskCommands;
use moatless_tasks::task::relations::TaskRelations;
use moatless_tasks::task::repositories::TaskRepositories;
use moatless_tasks::task_event::operations::TaskEvents;
use moatless_tasks::task_turn::operations::TaskTurns;
use moatless_types::http::HttpTimeouts;
use moatless_workspaces::plugin::Plugins;
use moatless_workspaces::plugin::sync::PluginSyncService;
use moatless_workspaces::repository::Repositories;
use moatless_workspaces::skill::fetcher::{GitHostSkillFetcher, SkillFetcher};
use moatless_workspaces::workspace::Workspaces;
use moatless_workspaces::workspace::credentials::service::WorkspaceCredentialService;

/// The ports one process has, plus the pool they were built from.
///
/// Cheap to clone (every field is `Arc`-wrapped); config is the input to
/// [`compose`], not part of its answer, so holding ports doesn't widen what a
/// consumer can read.
#[derive(Clone)]
pub struct Ports {
    /// The main connection pool. Raw-pool services take it from here rather
    /// than opening their own.
    pub pool: DbPool,

    pub tasks: Arc<TaskCommands>,
    /// E-(b) session-gate port: the one `may_access_task` bool the auth
    /// `ForwardAuth` gate needs, over `TaskDao`, so identity holds no `task`
    /// import.
    pub preview_access: Arc<dyn moatless_core::http_auth::PreviewAccess>,
    pub task_relations: Arc<TaskRelations>,
    pub task_repositories: Arc<TaskRepositories>,
    /// Where a fork's first turn branches from. Read by the creation service
    /// that writes it and by the delivery path that spends it.
    pub task_forks: Arc<TaskForks>,
    /// Task↔external-subject bindings (`task_bindings`).
    pub task_bindings: Arc<Bindings>,
    /// The binding store and the Loops that label its rows, behind the
    /// `TaskBindings` seam the Task band reads. Also serves `BindingProbe`.
    pub binding_directory: Arc<BindingDirectory>,
    pub task_events: Arc<TaskEvents>,
    /// Authoritative per-turn lifecycle state (`task_turns`).
    pub task_turns: Arc<TaskTurns>,
    pub messages: Arc<Messages>,
    pub feedback: Arc<FeedbackNotes>,
    /// Artifacts: the `task_artifacts` rows and their objects in S3.
    pub artifacts: Arc<Artifacts>,
    /// Memory: what agents keep for later Tasks.
    pub memories: Arc<Memories>,
    /// Record collections: every Artifact's records and the scoped ones.
    pub records: Arc<Records>,
    pub repositories: Arc<Repositories>,
    /// The narrowed read the task and loop bands take, over the same store.
    pub repository_reader: Arc<dyn moatless_workspace_ports::RepositoryReader>,
    /// The `tasks` table behind the published `TaskReader` seam.
    pub task_reader: Arc<moatless_tasks::ports::TaskProjection>,
    /// The conversation behind the published `TranscriptAppend` seam.
    pub transcript: Arc<moatless_tasks::ports::Transcript>,
    /// The `task_turns` table behind the published `TurnCounter` seam.
    pub turn_counter: Arc<moatless_tasks::ports::TurnLedger>,
    /// The `tags` table behind the published `TagResolver` seam.
    pub tag_resolver: Arc<moatless_tasks::ports::TagCatalog>,
    pub workspaces: Arc<Workspaces>,
    /// Every Workspace, from the deployment's Helm values.
    pub workspace_catalog: Arc<moatless_workspaces::workspace::catalog::WorkspaceCatalog>,
    /// The workspace, placement, and plugin stores behind the
    /// `WorkspaceResolver` port.
    pub workspace_resolver: Arc<moatless_workspaces::ports::WorkspaceProjection>,
    /// Reads a plugin's skills from its git source.
    pub skill_fetcher: Arc<dyn SkillFetcher>,
    /// The one sync of plugin content into stored skills, shared so its
    /// per-plugin locks and check interval hold across every reader.
    pub plugin_sync: Arc<PluginSyncService>,
    /// Provider credentials pinned to a Workspace (`workspace_credentials`).
    /// The highest-precedence source of a sandbox's provider credentials.
    pub workspace_credentials: Arc<WorkspaceCredentialService>,
    /// Which service proxies a Workspace has on; read by the proxy route and
    /// by `GetCredentials`, which hands their relay URLs.
    pub service_access: Arc<crate::service_proxy::ServiceAccess>,
    pub tags: Arc<Tags>,
    /// Uploads: the object, the metadata row, and who may read one back.
    pub files: Arc<Files>,
    pub plugins: Arc<Plugins>,
    /// The four Loop tables (`loops`, `loop_configs`, `subscriptions`,
    /// `schedules`), as a host reads and writes them.
    pub loops: Arc<Loops>,
    /// The Subscription reads an Adapter's webhook route makes.
    pub loop_reader: Arc<dyn LoopReader>,
    /// Adapter connections (`adapter_connections`).
    pub adapter_connections: Arc<AdapterConnections>,
    /// The same rows an Adapter routes against, unscoped.
    pub connection_routing: Arc<ConnectionRouting>,
    /// Durable admission for inbound Adapter deliveries. Shared by Adapter
    /// ingress and the worker-facing application state.
    pub adapter_delivery: Arc<dyn moatless_adapter_model::delivery::DeliveryAdmission>,
    pub adapter_delivery_worker: moatless_loops::adapters::delivery::AdapterDeliveryWorker,
    pub message_buffer_worker: moatless_loops::bindings::buffer::MessageBufferWorker,

    /// The `users` table behind the three identity ports peer crates read:
    /// `UserDisplay`, `UserResolver`, `CommitIdentity`.
    pub user_directory: Arc<moatless_identity::ports::UserDirectory>,
    /// The `provider_tokens` table behind the `HarnessCredentials` port.
    pub harness_credentials: Arc<moatless_identity::ports::HarnessTokens>,
    /// The `adapter_apps` tables behind the `AdapterAppReader` port an Adapter
    /// resolves its provider credentials through.
    pub adapter_apps: Arc<dyn moatless_adapter_model::apps::AdapterAppReader>,
    /// The one way to read, persist and refresh a provider-token credential.
    /// One per process: the lock that serializes a concurrent store lives in
    /// it.
    pub credentials: Arc<CredentialService>,
    /// Verifies sandbox-issued user tokens behind a port, so the token secret
    /// and `sandbox::jwt` stay out of the auth handlers that consume it.
    pub token_verifier: Arc<dyn moatless_core::http_auth::UserTokenVerifier>,
    /// Every way a sandbox reaches the backend takes its caller from here;
    /// `token_verifier` is the same instance behind the REST port.
    pub(crate) sandbox_callers: Arc<crate::proxy::caller::SandboxCallers>,
    /// The `secret_audit_events` trail `WorkspaceCredentialService` records its
    /// own writes to.
    pub secret_audits: Arc<SecretAudit>,

    /// Secret validation, encryption and resolution over the two secret DAOs.
    pub secrets: Arc<SecretService>,
    /// Secrets given to one Task, read only through `moat secret run`.
    pub task_secrets: Arc<moatless_identity::secret::task_secrets::TaskSecrets>,
    /// Mints and redeems the codes that pair a client on another device.
    pub pairing: Arc<DevicePairing>,
    /// Every configured GitHub App. One instance per process, so every caller
    /// shares its installation-token cache.
    pub github_apps: Arc<GitHubAppRegistry>,
    /// Convenience handle to the default (user-auth) App — equivalent to
    /// `github_apps.default_service()`.
    pub github_app_service: Option<Arc<GitHubAppService>>,
    /// The one way to a git-host token: a named identity and a repository, with
    /// no scope walk. Built here so the five credential ports it reads are
    /// supplied in one place.
    pub git_host_tokens: Arc<GitHostTokens>,
    /// The OAuth2 application registered for each Forgejo instance. One
    /// instance per process, shared by the connect flow and by token renewal.
    pub forgejo_instances: Arc<ForgejoInstances>,
    /// One source control driver per provider kind and host.
    pub source_control: Arc<moatless_source_control::SourceControlDrivers>,
    /// One person's Forgejo credential, per instance. Built here because the
    /// auth capsule's connect flow and the settings routes write the same rows.
    pub forgejo_access: Arc<ForgejoAccess>,

    /// The T3 band's own stores, for the UI-RPC router to read through.
    pub(crate) t3_graph: moatless_t3code::T3Graph,

    /// The sandbox band's store, for `AppState` to assemble the lifecycle
    /// handle and the reconciler over once the runtime and connector exist.
    pub(crate) sandbox_graph: SandboxGraph,

    /// The tasks band's stores, for `AppState` to assemble the workflow
    /// services over once the lifecycle handle and the connector exist.
    pub(crate) task_graph: TaskGraph,
    /// The loops band's stores, for `AppState` to build the routing, sync and
    /// reply services over once the ports they read exist.
    pub(crate) loop_graph: LoopGraph,
    /// Helm's `loops`, applied at startup and after every Loop sync; `None`
    /// when unset, and on a shadow backend (`run_migrations` off), whose
    /// values are not the deployment's.
    pub(crate) declared_loops:
        Option<Arc<moatless_loops::loops::activation::DeclaredLoopActivation>>,
    /// Run at every startup, Helm `loops` set or not.
    pub(crate) loop_run_as_check: Arc<moatless_loops::loops::activation::LoopRunAsCheck>,
    /// The unclaimed-user-message predicate the desired-state reconciler reads.
    pub(crate) pending_work: Arc<moatless_tasks::ports::PendingWork>,
}

/// Build every port this process has from its pool and configuration.
pub fn compose(pool: DbPool, config: &Config, s3: Option<moatless_s3::S3Storage>) -> Ports {
    let cipher = LocalEnvelopeSecretCipher::from_config(&config.secrets);

    let secret_audits = moatless_identity::compose::secret_audit(pool.clone());
    let secrets = moatless_identity::compose::secret_service(pool.clone(), cipher.clone());
    let task_secrets = moatless_identity::compose::task_secrets(pool.clone(), cipher.clone());

    let workspace_catalog = moatless_workspaces::compose::workspace_catalog(
        pool.clone(),
        config.declared_workspaces.clone(),
        moatless_workspaces::plugin::declared::DeclaredUserSkills::new(
            &config.declared_plugins,
            &config.auth.declared_users,
            &config
                .declared_workspaces
                .defaults
                .skills
                .clone()
                .unwrap_or_default(),
        ),
        moatless_identity::compose::user_directory(pool.clone(), &config.auth),
    );
    let workspaces = moatless_workspaces::compose::catalog_workspaces(workspace_catalog.clone());
    let workspace_credentials = moatless_workspaces::compose::workspace_credentials(
        pool.clone(),
        workspace_catalog.clone(),
        secret_audits.clone(),
        cipher.clone(),
    );

    let repositories = moatless_workspaces::compose::repositories(pool.clone());
    let repository_reader = moatless_workspaces::compose::repository_reader(pool.clone());
    let plugins = moatless_workspaces::compose::plugins(pool.clone(), workspace_catalog.clone());

    let connections =
        moatless_adapter_model::compose::adapter_connections(pool.clone(), &config.connections);

    let pairing = moatless_identity::compose::device_pairing(pool.clone());

    let github_apps = moatless_identity::compose::github_app_registry(config);
    let user_directory = moatless_identity::compose::user_directory(pool.clone(), &config.auth);
    let github_app_service = github_apps.default_service();

    let codex_http = Arc::new(codex_http(config.http.codex));
    let credentials = moatless_identity::compose::credentials(
        pool.clone(),
        codex_http,
        config.codex_oauth.refresh_url.clone(),
    );
    let harness_credentials = moatless_identity::compose::harness_credentials(pool.clone());
    let forgejo_instances = moatless_identity::compose::forgejo_instances(&config.connections);
    let forgejo_access = moatless_identity::compose::forgejo_access(
        pool.clone(),
        secrets.clone(),
        forgejo_instances.clone(),
        config.http.self_hosted_git,
    );
    let git_host_tokens = moatless_identity::compose::git_host_tokens(
        pool.clone(),
        github_app_service.clone(),
        github_apps.clone(),
        secrets.clone(),
        Some(workspace_credentials.clone()),
        forgejo_instances.clone(),
        config.http.self_hosted_git,
        config.auth.github_pats_disabled,
    );

    let source_control = super::source_control::drivers(
        config,
        git_host_tokens.clone(),
        forgejo_instances.clone(),
        connections.routing(),
    );
    let skill_fetcher: Arc<dyn SkillFetcher> =
        Arc::new(GitHostSkillFetcher::new(source_control.clone()));
    let plugin_sync = moatless_workspaces::compose::plugin_sync(
        pool.clone(),
        skill_fetcher.clone(),
        git_host_tokens.clone(),
    );
    let workspace_resolver = moatless_workspaces::compose::syncing_workspace_resolver(
        pool.clone(),
        workspace_catalog.clone(),
        plugin_sync.clone(),
    );
    let service_access = Arc::new(crate::service_proxy::ServiceAccess::new(
        Arc::new(config.service_proxies.services.clone()),
        config.service_proxies.broker_secrets,
        workspace_resolver.clone(),
        workspace_catalog.clone(),
    ));

    // The tasks band's own construction root owns its stores; this process takes
    // the capabilities over them, and `AppState` consumes the graph to assemble
    // the workflow services.
    let task_graph = moatless_tasks::compose::task_graph(pool.clone()).labelling_uncompiled(
        moatless_tasks::record_access::WorkspaceIsolation::new(
            workspace_resolver.clone(),
            config.sandbox.profiles.clone(),
        ),
    );
    let sandbox_graph = moatless_sandbox_control::compose::sandbox_graph(pool.clone());
    let sandbox_callers = Arc::new(crate::proxy::caller::SandboxCallers::new(
        sandbox_graph.sandbox_ingress(),
        sandbox_graph.token_generations(),
        config.sandbox.task_token_keys.clone(),
    ));

    // The loops band's own construction root owns its stores; this process takes
    // the capabilities over them, and `AppState` builds the routing, sync and
    // reply services from the graph.
    let loop_graph = moatless_loops::compose::loop_graph(pool.clone());
    let declared_loops = loop_graph.declared_loop_activation(
        user_directory.clone(),
        repository_reader.clone(),
        config
            .database
            .run_migrations
            .then(|| config.declared_loops.clone())
            .flatten(),
    );
    let loop_run_as_check = Arc::new(loop_graph.loop_run_as_check(user_directory.clone()));
    let task_bindings = loop_graph.bindings();
    let binding_directory = loop_graph.binding_directory();
    let loops = loop_graph.loops();
    let loop_reader = loop_graph.loop_reader();
    let adapter_delivery = loop_graph.delivery_admission();
    let adapter_delivery_worker = loop_graph.delivery_worker(config.server.worker_identity.clone());
    let message_buffer_worker =
        loop_graph.message_buffer_worker(config.server.worker_identity.clone());
    let pending_work = task_graph.pending_work();
    let task_events = task_graph.task_events();
    let task_turns = task_graph.task_turns();
    let turn_counter = task_graph.turn_ledger();
    let feedback = task_graph.feedback();
    let records = task_graph.records(repository_reader.clone(), workspace_resolver.clone());
    let artifacts = task_graph.artifacts(
        s3.clone(),
        Arc::new(config.s3.clone()),
        &config.auth.frontend_url,
        moatless_identity::auth::jwt::get_jwt_secret(config).map(String::from),
        records.clone(),
    );
    let memories = task_graph.memories(repository_reader.clone(), workspace_resolver.clone());
    let tags = task_graph.tags();
    let tag_resolver = task_graph.tag_catalog();
    // The T3 band's own construction root owns its read model; this process
    // supplies the Task band's reads it projects.
    let t3_graph = moatless_t3code::t3_graph(pool.clone(), &task_graph, workspaces.clone());

    Ports {
        tasks: task_graph.tasks(),
        preview_access: task_graph.preview_access(),
        task_reader: task_graph.task_reader(),
        task_relations: task_graph.relation_recorder(),
        task_repositories: task_graph.task_repositories(),
        task_forks: task_graph.fork_origins(),
        messages: task_graph.messages(),
        transcript: task_graph.transcript(),
        task_graph,
        loop_graph,
        declared_loops,
        loop_run_as_check,
        pending_work,
        task_bindings,
        binding_directory,
        task_events,
        task_turns,
        turn_counter,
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
        workspace_credentials,
        service_access,
        tags,
        tag_resolver,
        files: moatless_core::file_storage::compose::files(
            pool.clone(),
            s3,
            Arc::new(config.s3.clone()),
        ),
        plugins,
        loops,
        loop_reader,
        adapter_connections: connections.administration(),
        connection_routing: connections.routing(),
        adapter_delivery,
        adapter_delivery_worker,
        message_buffer_worker,

        user_directory,
        harness_credentials,
        adapter_apps: Arc::new(moatless_identity::ports::AdapterApps::new(Arc::new(
            config.connections.clone(),
        ))),
        credentials,
        token_verifier: sandbox_callers.clone(),
        sandbox_callers,
        secret_audits,

        secrets,
        task_secrets,
        pairing,
        github_apps,
        github_app_service,
        git_host_tokens,
        forgejo_instances,
        forgejo_access,
        source_control,

        t3_graph,

        // The sandbox band's own construction root owns its store; this process
        // takes the capabilities over it.
        sandbox_graph,

        pool,
    }
}

impl Ports {
    /// The sandbox band's construction handle, for a host that assembles its
    /// own lifecycle over mock runtime adapters.
    pub fn sandbox_graph(&self) -> &SandboxGraph {
        &self.sandbox_graph
    }

    /// Build the auth capsule over the application-owned ports.
    pub fn build_authentication(
        &self,
        config: Arc<Config>,
    ) -> Result<moatless_identity::auth::Authentication, moatless_identity::auth::error::AuthError>
    {
        let accesses = crate::sandbox_access::SandboxAccesses::new(
            &config.sandbox.profiles,
            self.sandbox_graph.sandbox_ingress(),
            self.workspace_resolver.clone(),
            self.task_graph.task_accesses(),
            Arc::new(crate::task_access::PolicyCompiler::from_ports(
                self,
                config.clone(),
            )),
            self.task_reader.clone(),
            self.transcript.clone(),
        );
        let sandbox_access = accesses
            .gated()
            .map(|accesses| accesses as Arc<dyn moatless_core::http_auth::SandboxAccessReader>);
        moatless_identity::auth::Authentication::build(
            config,
            self.pool.clone(),
            moatless_identity::auth::AuthenticationPorts {
                github_app_service: self.github_app_service.clone(),
                git_host_tokens: self.git_host_tokens.clone(),
                forgejo_access: self.forgejo_access.clone(),
                secrets: self.secrets.clone(),
                preview_access: self.preview_access.clone(),
                token_verifier: self.token_verifier.clone(),
                sandbox_access,
                sandbox_clearance: Some(accesses),
                user_access: self.user_directory.access(),
            },
        )
    }
}

/// Codex refresh's client.
///
/// Panics when the TLS backend cannot be loaded, as `reqwest::Client::new`
/// does.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "sets the timeouts `Config::http` holds, and fails as `Client::new` would"
)]
fn codex_http(timeouts: HttpTimeouts) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(timeouts.connect)
        .timeout(timeouts.total)
        .user_agent(moatless_core::USER_AGENT)
        .build()
        .expect("the TLS backend initialises")
}
