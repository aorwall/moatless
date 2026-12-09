//! The credentials a sandbox is issued.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use tonic::{Request, Response, Status};
use tracing::{debug, info, warn};

use moatless_access::{Operation, SecretScope};
use sandbox_proto::auth::network_secret_placeholder;
use sandbox_proto::{GetCredentialsRequest, GetCredentialsResponse};

use crate::sandbox::secrets::{
    PrimaryRepository, TaskCredentialInputs, TaskCredentialTargets, resolve_task_actor,
    resolve_task_credential_targets, resolve_task_credentials, resolve_workspace_credentials,
    resolve_workspace_env_vars,
};
use moatless_core::sandbox_jwt as jwt;
use moatless_core::secret_keys;
use moatless_types::access_control::{Actor, Scope, ScopeContext};
use moatless_types::attribution::Attribution;
use moatless_types::credential_key;
use moatless_workspace_ports::WorkspaceResolver;
use moatless_workspace_types::repository::SourceControlRepo;

use super::authorize::TaskGrant;
use super::state::BackendSandboxServiceImpl;

/// Known credential env var names, used as the map keys in
/// `GetCredentialsResponse`.
pub(crate) struct CredentialKey;

impl CredentialKey {
    /// Re-minted every fetch, so the sandbox's 15-minute refresh loop
    /// propagates a rotation.
    pub const USER_AUTH_TOKEN: &str = credential_key::USER_AUTH_TOKEN;
    pub const GITLAB_TOKEN: &str = secret_keys::GITLAB_TOKEN;
}

impl BackendSandboxServiceImpl {
    /// Mint the long-lived user auth token delivered over `GetCredentials`.
    ///
    /// Bound to the grant's Sandbox at the generation the presented token
    /// carries, which the grant has just checked is current; returns `None`
    /// when the secret is unset, so the sandbox keeps its existing token.
    fn mint_user_auth_token(&self, grant: &TaskGrant) -> Option<String> {
        let secret = self.task_token_keys.as_ref()?;
        let ttl = self.backend_config.sandbox.user_token_ttl_secs;
        let user_id = grant.ctx.user_id.as_str();
        match jwt::generate_user_auth_token(
            user_id,
            &grant.login,
            &grant.sandbox_id,
            grant.token_generation,
            secret,
            ttl,
        ) {
            Ok(token) => Some(token),
            Err(e) => {
                warn!(error = %e, user_id, "Failed to mint user auth token for credentials");
                None
            }
        }
    }
}

/// The identity a task's credentials resolve for, on behalf of the Sandbox's
/// driver, else its owner. The token's user, which the grant checked is that
/// person, stands in only where no Sandbox row was read.
async fn task_actor(
    service: &BackendSandboxServiceImpl,
    targets: &TaskCredentialTargets,
    grant: &TaskGrant,
) -> Actor {
    let person = targets
        .identity
        .acting_user_id
        .as_deref()
        .unwrap_or(&grant.ctx.user_id);
    resolve_task_actor(
        service.handlers.as_ref().map(|h| &h.workspace_resolver),
        targets.workspace_id.as_deref(),
        targets.identity.pinned_run_as.as_deref(),
        person,
    )
    .await
}

/// The route secrets of the zone `workspace_id`'s pods run in, as
/// `(key, hosts)`. Empty with no `TASK_TOKEN_SECRET`; an unreadable Workspace
/// leaves them all out, so the pod lacks them and never holds a value.
async fn network_secrets(
    service: &BackendSandboxServiceImpl,
    workspace_id: Option<&str>,
) -> Vec<(String, Vec<String>)> {
    let (Some(_), Some(handlers)) = (&service.task_token_keys, &service.handlers) else {
        return Vec::new();
    };
    let profiles = &service.backend_config.sandbox.profiles;
    if !profiles
        .zones()
        .any(|(_, zone)| !zone.route_secrets.is_empty())
    {
        return Vec::new();
    }
    let granted = match workspace_id {
        Some(id) => match handlers.workspace_resolver.resolve(id).await {
            Ok(workspace) => workspace.and_then(|w| w.profile),
            Err(error) => {
                warn!(%error, workspace_id = id, "Failed to read the workspace's granted profile");
                return Vec::new();
            }
        },
        None => None,
    };
    route_secret_keys(profiles, granted.as_deref())
        .into_iter()
        .map(|(key, hosts)| (key, hosts.into_iter().collect()))
        .collect()
}

/// The route secrets of the zone a Workspace granted `granted` runs its pods
/// in, as `key -> hosts`; without a grant, those of every role default's zone,
/// since which default a pod gets turns on its people's roles. The gateway
/// resolves a key in the pod's own zone only, so a placeholder from another
/// zone is refused there rather than swapped.
fn route_secret_keys(
    profiles: &moatless_core::sandbox_profiles::SandboxProfiles,
    granted: Option<&str>,
) -> BTreeMap<String, BTreeSet<String>> {
    let defaults = profiles.role_defaults();
    let names: Vec<&str> = if let Some(name) = granted {
        vec![name]
    } else {
        [defaults.admin.as_deref(), defaults.user.as_deref()]
            .into_iter()
            .flatten()
            .collect()
    };
    let mut keys: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for secret in names
        .into_iter()
        .filter_map(|name| profiles.zone(name))
        .flat_map(|zone| &zone.route_secrets)
    {
        keys.entry(secret.key.clone())
            .or_default()
            .insert(secret.host.clone());
    }
    keys
}

/// The route secrets of `task_id`'s zone, which [`get_credentials`] gives the
/// pod placeholders for.
pub(super) async fn task_network_secrets(
    service: &BackendSandboxServiceImpl,
    task_id: &str,
) -> Vec<(String, Vec<String>)> {
    let targets =
        resolve_task_credential_targets(service.handlers.as_ref().map(|h| &h.sandboxes), task_id)
            .await;
    network_secrets(service, targets.workspace_id.as_deref()).await
}

/// The placeholder `sandbox_id` holds for each network secret, by key.
fn placeholders(
    secret: &str,
    sandbox_id: &str,
    network_secrets: Vec<(String, Vec<String>)>,
) -> HashMap<String, String> {
    network_secrets
        .into_iter()
        .map(|(key, _)| {
            let placeholder = network_secret_placeholder(secret, sandbox_id, &key);
            (key, placeholder)
        })
        .collect()
}

/// The Workspace's primary repository, its first placement, on its host;
/// `None` when it has none or is unreadable, which commits as the run-as
/// identity.
async fn primary_repository(
    workspaces: &Arc<dyn WorkspaceResolver>,
    workspace_id: &str,
) -> Option<SourceControlRepo> {
    let placements = workspaces
        .placements(workspace_id)
        .await
        .map_err(|error| {
            warn!(%error, workspace_id, "Failed to read the workspace placements for the commit author");
        })
        .ok()?;
    placements.into_iter().next()?.repository?.remote?.host_repo
}

/// True iff the Workspace's granted profile has a sealed egress zone, whose
/// sandboxes get no user or global secret: it holds no credential its gateway
/// does not inject. Any other zone keeps them. A role default is never sealed
/// (see [`moatless_core::sandbox_profiles::SandboxProfiles::from_env`]), so
/// the grant alone decides.
async fn runs_in_sealed_zone(
    profiles: &moatless_core::sandbox_profiles::SandboxProfiles,
    workspaces: &Arc<dyn WorkspaceResolver>,
    workspace_id: &str,
) -> Result<bool, Status> {
    if !profiles.zones().any(|(_, zone)| zone.sealed) {
        return Ok(false);
    }
    let workspace = workspaces.resolve(workspace_id).await.map_err(|error| {
        warn!(%error, workspace_id, "Failed to read the workspace's granted profile");
        Status::internal("Failed to resolve the workspace's granted profile")
    })?;
    Ok(workspace
        .and_then(|w| w.profile)
        .is_some_and(|profile| profiles.zone(&profile).is_some_and(|zone| zone.sealed)))
}

/// Whether [`withheld_services`] withholds what it would refuse. False while
/// the sealed lockdown only logs, like the REST and proxy gates.
const LOCKDOWN_ENFORCED: bool = false;

/// The enabled services of `workspace_id` whose URL and token env a pod of
/// the Sealed Sandbox `sandbox_id` is not handed: each its zone relays none
/// of, or its `services` lever does not list, `availability: all` ones too.
/// Each writes a `gate="credentials"` decision line; the set stays empty
/// until [`LOCKDOWN_ENFORCED`].
async fn withheld_services(
    service: &BackendSandboxServiceImpl,
    handlers: &super::state::HandlerDbPorts,
    sandbox_id: &str,
    workspace_id: &str,
) -> BTreeSet<String> {
    use moatless_core::http_auth::SandboxAccessReader;
    let Some(accesses) = service.authorizer.accesses() else {
        return BTreeSet::new();
    };
    let access = match accesses.access(sandbox_id).await {
        Ok(access) if access.is_sealed() => access,
        Ok(_) => return BTreeSet::new(),
        Err(error) => {
            warn!(%error, sandbox_id, "Could not read the sandbox's Task access for its service URLs");
            return BTreeSet::new();
        }
    };
    let enabled = match handlers.service_access.enabled(workspace_id).await {
        Ok(enabled) => enabled,
        Err(error) => {
            warn!(%error, workspace_id, "Failed to resolve the workspace's service proxies");
            return BTreeSet::new();
        }
    };
    let refused: BTreeSet<String> = enabled
        .iter()
        .filter(|name| !relays(&access, name))
        .cloned()
        .collect();
    for name in &refused {
        warn!(
            target: moatless_access::DECISION_LOG,
            gate = "credentials",
            sandbox_id,
            access = access.name(),
            service = %name,
            verdict = "refuse",
            enforced = LOCKDOWN_ENFORCED,
            "Task access decision: a sealed pod is handed no URL for a service its policy does not list"
        );
    }
    if LOCKDOWN_ENFORCED {
        refused
    } else {
        BTreeSet::new()
    }
}

/// Writes a `Secrets` decision line for each scope the task's `secrets` lever
/// leaves out that answers a key in `credentials`, naming those keys as its
/// place. Log-only, like the lockdown: the pod still gets them.
async fn log_withheld_secrets(
    service: &BackendSandboxServiceImpl,
    secrets: &dyn moatless_ports::identity::SecretResolver,
    sandbox_id: &str,
    task_id: &str,
    user_id: &str,
    credentials: &HashMap<String, String>,
) {
    use moatless_core::http_auth::SandboxAccessReader;
    let Some(accesses) = service.authorizer.accesses() else {
        return;
    };
    let access = match accesses.access(sandbox_id).await {
        Ok(access) => access,
        Err(error) => {
            warn!(%error, sandbox_id, "Could not read the sandbox's Task access");
            return;
        }
    };
    if access.secret_scopes().len() == SecretScope::ALL.len() {
        return;
    }
    let origins = match secrets.origins(user_id).await {
        Ok(origins) => origins,
        Err(error) => {
            warn!(%error, task_id, "Could not read which scopes answer the task's secrets");
            return;
        }
    };
    for (scope, keys) in withheld_secrets(&access, &origins, credentials) {
        let operation = Operation::Secret(scope);
        moatless_core::decision_log::Decision {
            gate: "grpc",
            sandbox_id,
            task_id: Some(task_id),
            access: &access,
            operation,
        }
        .record_at(
            &keys.join(","),
            &moatless_access::decide(&access, operation),
            false,
        );
    }
}

/// The keys in `credentials`, sorted, that each scope `access` leaves out
/// answers, by `origins`; a scope that answers none is absent.
fn withheld_secrets<'a>(
    access: &moatless_access::TaskAccess,
    origins: &HashMap<String, Scope>,
    credentials: &'a HashMap<String, String>,
) -> Vec<(SecretScope, Vec<&'a str>)> {
    let granted = access.secret_scopes();
    [
        (SecretScope::User, Scope::User),
        (SecretScope::Team, Scope::Global),
    ]
    .into_iter()
    .filter(|(scope, _)| !granted.contains(scope))
    .filter_map(|(scope, stored)| {
        // A brokered key holds the placeholder, not the stored value.
        let mut keys: Vec<&str> = credentials
            .iter()
            .filter(|(key, value)| {
                origins.get(key.as_str()) == Some(&stored)
                    && value.as_str() != moatless_core::service_proxies::BROKERED_PLACEHOLDER
            })
            .map(|(key, _)| key.as_str())
            .collect();
        keys.sort_unstable();
        (!keys.is_empty()).then_some((scope, keys))
    })
    .collect()
}

/// Whether a pod on the Sealed `access` reaches `service` through its zone.
fn relays(access: &moatless_access::TaskAccess, service: &str) -> bool {
    let listed = match access.levers().get(moatless_access::LeverKey::Services) {
        moatless_access::Value::Set(names) => names.contains(service),
        _ => false,
    };
    listed && moatless_access::decide(access, moatless_access::Operation::ServiceProxy).is_ok()
}

/// Return credentials for sandbox initialization: the task token, the git
/// identity and the actor's secrets, never a model credential (see
/// [`resolve_task_credentials`]).
///
/// Resolution chain, most-specific first: Workspace-pinned credentials, then
/// Workspace `env_vars`, then scoped global/user secrets.
#[tracing::instrument(
    skip_all,
    fields(
        request_id = %uuid::Uuid::new_v4(),
        task_id = tracing::field::Empty,
        user_id = tracing::field::Empty
    )
)]
pub(super) async fn get_credentials(
    service: &BackendSandboxServiceImpl,
    request: Request<GetCredentialsRequest>,
) -> Result<Response<GetCredentialsResponse>, Status> {
    // Both the bootstrap token and the long-lived user token are accepted here.
    let task_id = request.get_ref().task_id.clone();
    let grant = service
        .authorizer
        .authorize_bootstrap(&request, &task_id)
        .await?;
    let req = request.into_inner();
    tracing::Span::current().record("task_id", req.task_id.as_str());
    tracing::Span::current().record("user_id", grant.ctx.user_id.as_str());

    debug!(
        task_id = %req.task_id,
        user_id = %grant.ctx.user_id,
        "GetCredentials request"
    );

    let handlers = service.handlers.as_ref();
    let targets =
        resolve_task_credential_targets(handlers.map(|h| &h.sandboxes), &req.task_id).await;
    // A workspace credential that cannot be read must not degrade into the
    // run-as user's own token: the sandbox would come up authenticated as the
    // wrong account. Failing the fetch leaves the pod retrying instead.
    let workspace_credentials = resolve_workspace_credentials(
        handlers.map(|h| &h.workspace_credentials),
        targets.workspace_id.as_deref(),
    )
    .await
    .map_err(|e| {
        warn!(
            error = %e,
            task_id = %req.task_id,
            workspace_id = ?targets.workspace_id,
            "Failed to resolve workspace credentials"
        );
        Status::internal("Failed to resolve workspace credentials")
    })?;
    let workspace_credential_count = workspace_credentials.len();
    let actor = task_actor(service, &targets, &grant).await;
    let task = match handlers {
        Some(handlers) => {
            #[expect(
                clippy::disallowed_methods,
                reason = "the Sandbox grant already authorized this Task"
            )]
            let scope = ScopeContext::system();
            handlers
                .tasks
                .find_by_id(&req.task_id, &scope)
                .await
                .map_err(|error| {
                    warn!(%error, task_id = %req.task_id, "Failed to read task reporter");
                    Status::internal("Failed to resolve task reporter")
                })?
        }
        None => None,
    };
    let attribution = Attribution {
        reporter: task.as_ref().and_then(|t| t.reporter_user_id.clone()),
        ..targets.identity.attribution()
    };
    let primary = match (handlers, targets.workspace_id.as_deref()) {
        (Some(handlers), Some(workspace_id)) => {
            match primary_repository(&handlers.workspace_resolver, workspace_id).await {
                Some(repo) => match handlers.source_control.for_repo(&repo).await {
                    Ok(driver) => Some((repo, driver)),
                    Err(error) => {
                        warn!(%error, %repo, "No driver for the primary repository; committing as the run-as identity");
                        None
                    }
                },
                None => None,
            }
        }
        _ => None,
    };
    // Workspace-scoped configuration travels on this channel and not only the
    // pod spec: the per-turn map overlays the pod env, so a workspace var
    // delivered solely through the plan loses to a user- or global-scoped secret.
    let workspace_env_vars = resolve_workspace_env_vars(
        handlers.map(|h| &h.workspace_resolver),
        targets.workspace_id.as_deref(),
    )
    .await;
    let in_sealed_zone = match (handlers, targets.workspace_id.as_deref()) {
        (Some(handlers), Some(workspace_id)) => {
            runs_in_sealed_zone(
                &service.backend_config.sandbox.profiles,
                &handlers.workspace_resolver,
                workspace_id,
            )
            .await?
        }
        _ => false,
    };
    // In a zone and outside one: outside, the placeholder reaches no gateway
    // and does nothing.
    let network_placeholders = match &service.task_token_keys {
        Some(keys) => placeholders(
            keys.signing(),
            &grant.sandbox_id,
            network_secrets(service, targets.workspace_id.as_deref()).await,
        ),
        None => HashMap::new(),
    };
    let mut credentials = resolve_task_credentials(TaskCredentialInputs {
        task_id: &req.task_id,
        actor: &actor,
        attribution: &attribution,
        primary_repository: primary.as_ref().map(|(repo, driver)| PrimaryRepository {
            repo,
            credentials: driver.credentials.as_ref(),
        }),
        secrets: handlers.filter(|_| !in_sealed_zone).map(|h| &h.secrets),
        git_host_tokens: handlers.map(|h| &h.git_host_tokens),
        users: handlers.map(|h| &h.commit_identity),
        workspace_credentials,
        workspace_env_vars,
        gitlab_token_to_pods: handlers.is_none_or(|h| h.gitlab_token_to_pods),
        network_placeholders,
    })
    .await;

    // After resolution so a Task's own setting wins over a Workspace env var of
    // the same name.
    if let Some(task) = &task {
        for (name, value) in task.agent_properties.agent_env() {
            credentials.insert(name.to_string(), value.to_string());
        }
    }

    if let Some(handlers) = handlers {
        let withheld = match targets.workspace_id.as_deref() {
            Some(workspace_id) => {
                withheld_services(service, handlers, &grant.sandbox_id, workspace_id).await
            }
            None => BTreeSet::new(),
        };
        // Brokered secrets are dropped before the Workspace is read, so a
        // failed read leaves the pod without its service URLs, never with a
        // secret.
        if let Err(error) = handlers
            .service_access
            .shape_pod_credentials(targets.workspace_id.as_deref(), &mut credentials, &withheld)
            .await
        {
            warn!(%error, task_id = %req.task_id, "Failed to resolve the workspace's service proxies");
        }
    }

    if let Some(handlers) = handlers.filter(|_| !in_sealed_zone) {
        log_withheld_secrets(
            service,
            handlers.secrets.as_ref(),
            &grant.sandbox_id,
            &req.task_id,
            actor.user_id(),
            &credentials,
        )
        .await;
    }

    if let Some(user_token) = service.mint_user_auth_token(&grant) {
        credentials.insert(CredentialKey::USER_AUTH_TOKEN.to_string(), user_token);
    }

    info!(
        task_id = %req.task_id,
        user_id = %grant.ctx.user_id,
        has_gitlab = credentials.contains_key(CredentialKey::GITLAB_TOKEN),
        workspace_credential_count,
        "Credentials resolved"
    );

    Ok(Response::new(GetCredentialsResponse {
        credentials,
        model_gateway: true,
    }))
}

#[cfg(test)]
mod tests {
    use moatless_core::sandbox_profiles::SandboxProfiles;
    use moatless_workspace_ports::{MockWorkspaceResolver, ResolvedWorkspace};

    use super::*;

    #[test]
    fn a_left_out_scope_withholds_only_the_keys_it_answers_in_the_pod() {
        let access = |scopes: serde_json::Value| {
            moatless_access::TaskAccess::from_stored(&serde_json::json!({
                "levers": {"secrets": scopes},
                "version": 1,
            }))
            .expect("a stored access")
        };
        let origins: HashMap<String, Scope> = [
            ("MINE", Scope::User),
            ("SHARED", Scope::Global),
            ("BROKERED", Scope::Global),
            ("NOT_SENT", Scope::Global),
        ]
        .into_iter()
        .map(|(k, s)| (k.to_string(), s))
        .collect();
        let credentials: HashMap<String, String> = [
            ("MINE", "v"),
            ("SHARED", "v"),
            (
                "BROKERED",
                moatless_core::service_proxies::BROKERED_PLACEHOLDER,
            ),
            ("WORKSPACE", "v"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let task_only = access(serde_json::json!(["task"]));
        assert_eq!(
            withheld_secrets(&task_only, &origins, &credentials),
            vec![
                (SecretScope::User, vec!["MINE"]),
                (SecretScope::Team, vec!["SHARED"]),
            ]
        );
        let all = access(serde_json::json!("any"));
        assert!(withheld_secrets(&all, &origins, &credentials).is_empty());
        let no_user_keys: HashMap<String, String> =
            [("SHARED".to_string(), "v".to_string())].into();
        let user_team = access(serde_json::json!(["task", "team"]));
        assert!(withheld_secrets(&user_team, &origins, &no_user_keys).is_empty());
    }

    fn sealed_access(services: serde_json::Value, relays_any: bool) -> moatless_access::TaskAccess {
        moatless_access::TaskAccess::from_stored(&serde_json::json!({
            "levers": {"services": services},
            "profile": "p",
            "sealed": {"serviceProxy": relays_any},
            "version": 1,
        }))
        .expect("a stored access")
    }

    #[test]
    fn a_sealed_pod_reaches_only_the_services_its_policy_lists_through_a_relaying_zone() {
        let listed = sealed_access(serde_json::json!(["grafana"]), true);
        assert!(relays(&listed, "grafana"));
        assert!(!relays(&listed, "npm"));
        let no_relay = sealed_access(serde_json::json!(["grafana"]), false);
        assert!(!relays(&no_relay, "grafana"));
        let any = sealed_access(serde_json::json!("any"), true);
        assert!(relays(&any, "npm"));
    }

    fn zones() -> SandboxProfiles {
        SandboxProfiles::from_env(|key| match key {
            "SANDBOX_PROFILES" => Some(
                r#"{"obs":{"serviceAccount":"o","zone":{"gateway":"gw","gatewayHost":"g","clusterIp":"172.20.0.50","sealed":true}},
                    "user":{"serviceAccount":"u","zone":{"gateway":"gw","gatewayHost":"g","clusterIp":"172.20.0.51"}},
                    "cluster-reader":{"serviceAccount":"r"}}"#
                    .to_string(),
            ),
            "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("t".to_string()),
            _ => None,
        })
        .unwrap()
    }

    fn resolver(profile: Option<&str>) -> Arc<dyn WorkspaceResolver> {
        let profile = profile.map(str::to_string);
        let mut resolver = MockWorkspaceResolver::new();
        resolver.expect_resolve().returning(move |id| {
            Ok(Some(ResolvedWorkspace {
                id: id.to_string(),
                name: "ws".to_string(),
                docker_image: None,
                docker_access: None,
                system_prompt: None,
                setup_commands: None,
                env_vars: None,
                resources: None,
                language_servers: None,
                profile: profile.clone(),
                node_selector: None,
                services: Vec::new(),
                run_as_user_id: None,
                deleted: false,
            }))
        });
        Arc::new(resolver)
    }

    #[tokio::test]
    async fn only_a_sealed_profile_withholds_secrets() {
        let sealed = |zones: SandboxProfiles, profile: Option<&'static str>| async move {
            runs_in_sealed_zone(&zones, &resolver(profile), "w")
                .await
                .unwrap()
        };
        assert!(sealed(zones(), Some("obs")).await);
        assert!(!sealed(zones(), Some("user")).await);
        assert!(!sealed(zones(), Some("cluster-reader")).await);
        assert!(!sealed(zones(), None).await);
        assert!(!sealed(SandboxProfiles::default(), Some("obs")).await);
    }

    #[tokio::test]
    async fn an_unreadable_workspace_fails_rather_than_sending_secrets() {
        let mut failing = MockWorkspaceResolver::new();
        failing
            .expect_resolve()
            .returning(|_| Err(moatless_types::store::StoreError::new("down")));
        let failing: Arc<dyn WorkspaceResolver> = Arc::new(failing);
        assert!(runs_in_sealed_zone(&zones(), &failing, "w").await.is_err());
    }

    /// The pod map holds the placeholder and never the value, in a sealed
    /// zone (no scoped secrets) and outside one (the plain ones).
    #[tokio::test]
    async fn a_pod_gets_a_placeholder_for_a_route_secret() {
        use moatless_ports::identity::{MockSecretResolver, SecretResolver};
        use moatless_types::attribution::Attribution;

        let mut plain = MockSecretResolver::new();
        plain
            .expect_plaintext()
            .returning(|_| Ok(HashMap::from([("PLAIN".to_string(), "p".to_string())])));
        let plain: Arc<dyn SecretResolver> = Arc::new(plain);
        let actor = Actor::of("u1");
        let attribution = Attribution {
            driver: None,
            reporter: None,
            owner: None,
        };
        let network = vec![(
            "LINEAR_API_KEY".to_string(),
            vec!["api.linear.app".to_string()],
        )];

        for (in_zone, secrets) in [(true, None), (false, Some(&plain))] {
            let credentials = resolve_task_credentials(TaskCredentialInputs {
                task_id: "t1",
                actor: &actor,
                attribution: &attribution,
                primary_repository: None,
                secrets,
                git_host_tokens: None,
                users: None,
                workspace_credentials: HashMap::new(),
                workspace_env_vars: HashMap::new(),
                gitlab_token_to_pods: false,
                network_placeholders: placeholders("secret", "sandbox-1", network.clone()),
            })
            .await;

            assert_eq!(
                credentials["LINEAR_API_KEY"],
                network_secret_placeholder("secret", "sandbox-1", "LINEAR_API_KEY"),
                "in_zone={in_zone}"
            );
            assert_eq!(credentials.contains_key("PLAIN"), !in_zone);
        }
        assert_ne!(
            placeholders("secret", "sandbox-1", network.clone()),
            placeholders("secret", "sandbox-2", network)
        );
    }
    /// `team` routes `api.example.com` with `LIVE` and `TEST` on it; `audit`
    /// routes `other.example.com` with `AUDIT`. Role defaults: `audit` and
    /// `team`.
    fn route_zones() -> SandboxProfiles {
        let zone = |ip: &str, host: &str, secrets: &str| {
            format!(
                r#"{{"gateway":"gw","gatewayHost":"g","clusterIp":"{ip}","caConfigMap":"ca",
                    "hostAliases":["{host}"],"routeSecrets":[{secrets}]}}"#
            )
        };
        let profiles = format!(
            r#"{{"team":{{"serviceAccount":"t","zone":{}}},"audit":{{"serviceAccount":"a","zone":{}}}}}"#,
            zone(
                "172.20.0.51",
                "api.example.com",
                r#"{"host":"api.example.com","key":"LIVE","secretRef":{"name":"s","key":"L"}},
                   {"host":"api.example.com","key":"TEST","secretRef":{"name":"s","key":"T"}}"#
            ),
            zone(
                "172.20.0.52",
                "other.example.com",
                r#"{"host":"other.example.com","key":"AUDIT","secretRef":{"name":"s","key":"A"}}"#
            ),
        );
        SandboxProfiles::from_env(|key| match key {
            "SANDBOX_PROFILES" => Some(profiles.clone()),
            "SANDBOX_ROLE_DEFAULTS" => Some(r#"{"admin":"audit","user":"team"}"#.to_string()),
            "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("t".to_string()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn a_granted_workspace_gets_its_own_zones_route_secrets_only() {
        let keys = route_secret_keys(&route_zones(), Some("team"));
        assert_eq!(keys.keys().collect::<Vec<_>>(), ["LIVE", "TEST"]);
        assert!(keys["LIVE"].contains("api.example.com"));
    }

    #[test]
    fn without_a_grant_every_role_defaults_route_secrets_are_issued() {
        let keys = route_secret_keys(&route_zones(), None);
        assert_eq!(keys.keys().collect::<Vec<_>>(), ["AUDIT", "LIVE", "TEST"]);
    }
}
