//! The credentials a sandbox is issued.

use moatless_types::workspace::WorkspaceId;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use tonic::{Request, Response, Status};
use tracing::{debug, info, warn};

use sandbox_proto::auth::network_secret_placeholder;
use sandbox_proto::{GetCredentialsRequest, GetCredentialsResponse};

use crate::sandbox::secrets::{
    PrimaryRepository, TaskCredentialInputs, TaskCredentialTargets, resolve_task_actor,
    resolve_task_credential_targets, resolve_task_credentials, resolve_workspace_env_vars,
};
use moatless_core::sandbox_jwt as jwt;
use moatless_core::secret_keys;
use moatless_types::access_control::{Actor, ScopeContext};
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
        Some(id) => match handlers
            .workspace_resolver
            .resolve(&WorkspaceId::new(id))
            .await
        {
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
pub(crate) fn route_secret_keys(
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
        .placements(&WorkspaceId::new(workspace_id))
        .await
        .map_err(|error| {
            warn!(%error, workspace_id, "Failed to read the workspace placements for the commit author");
        })
        .ok()?;
    placements.into_iter().next()?.repository?.remote?.host_repo
}

/// Return credentials for sandbox initialization: the task token, the git
/// identity, the Workspace's `env_vars` and the route secrets' placeholders;
/// see [`resolve_task_credentials`].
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
    // On this channel and not only the pod spec, so a change reaches a pod
    // that is already running.
    let workspace_env_vars = resolve_workspace_env_vars(
        handlers.map(|h| &h.workspace_resolver),
        targets.workspace_id.as_deref(),
    )
    .await;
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
        git_host_tokens: handlers.map(|h| &h.git_host_tokens),
        users: handlers.map(|h| &h.commit_identity),
        workspace_env_vars,
        gitlab_token_to_pods: handlers.is_none_or(|h| h.gitlab_token_to_pods),
        agent_env: task
            .as_ref()
            .map_or_else(Vec::new, |task| task.agent_properties.agent_env()),
        network_placeholders,
    })
    .await;

    if let Some(user_token) = service.mint_user_auth_token(&grant) {
        credentials.insert(CredentialKey::USER_AUTH_TOKEN.to_string(), user_token);
    }

    info!(
        task_id = %req.task_id,
        user_id = %grant.ctx.user_id,
        has_gitlab = credentials.contains_key(CredentialKey::GITLAB_TOKEN),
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

    use super::*;

    #[test]
    fn a_placeholder_is_bound_to_its_sandbox() {
        let network = vec![(
            "LINEAR_API_KEY".to_string(),
            vec!["api.linear.app".to_string()],
        )];
        let mine = placeholders("secret", "sandbox-1", network.clone());
        assert_eq!(
            mine["LINEAR_API_KEY"],
            network_secret_placeholder("secret", "sandbox-1", "LINEAR_API_KEY")
        );
        assert_ne!(mine, placeholders("secret", "sandbox-2", network));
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
