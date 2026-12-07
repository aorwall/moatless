//! Resolving a service proxy request to a policy decision and a credential.

use std::collections::HashMap;
use std::sync::Arc;

use moatless_core::proxy_rules::{Caller, NormalPath, Verdict};
use moatless_core::service_proxies::{Injection, ServiceProxy};
use moatless_ports::identity::SecretResolver;
use moatless_sandbox_control::secrets::{
    resolve_brokered_secret, resolve_task_actor, resolve_workspace_credentials,
};
use moatless_types::http::HttpStreamTimeouts;
use moatless_workspace_ports::{WorkspaceCredentialReader, WorkspaceResolver};
use tracing::warn;

use super::access::ServiceAccess;
use crate::proxy::caller::{SandboxCallers, SandboxScope};
use crate::secret_refs::SecretRefs;

/// Why a request was answered without reaching the upstream. Each message is
/// returned to the tool, so it names the setting that would change it.
#[derive(Debug, thiserror::Error)]
pub enum ServiceProxyError {
    #[error("{0}")]
    Unauthorized(String),
    #[error("No service proxy named `{0}` is defined in SERVICE_PROXIES_JSON")]
    UnknownService(String),
    #[error("{0}")]
    NotEnabled(String),
    #[error("{0}")]
    BadPath(String),
    #[error("{0}")]
    Refused(String),
    #[error("The request body is larger than this service's {0}-byte limit")]
    TooLarge(usize),
    #[error("{0}")]
    NoCredential(String),
    #[error("{0}")]
    Upstream(String),
}

/// A request [`ServiceProxyGateway::authorize`] allows: the rule that allowed
/// it and the credential to inject.
pub(crate) struct Decision {
    pub rule: String,
    pub secret: String,
}

/// The headers that carry `secret` to `service`'s upstream; none for a
/// `query` credential, which goes in the URL instead. Refuses a value that is
/// not visible ASCII, such as a secret with a trailing newline, rather than
/// sending the request without its credential.
pub(crate) fn injected_headers(
    service: &ServiceProxy,
    secret: &str,
) -> Result<Vec<(String, String)>, ServiceProxyError> {
    let headers = match &service.credential.inject {
        Injection::Bearer => vec![("authorization".to_string(), format!("Bearer {secret}"))],
        Injection::Header { name, prefix } => vec![(name.clone(), format!("{prefix}{secret}"))],
        Injection::Basic { username } => {
            use base64::Engine as _;
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{secret}"));
            vec![("authorization".to_string(), format!("Basic {encoded}"))]
        }
        Injection::Query { .. } => Vec::new(),
    };
    let visible = |value: &str| {
        value
            .bytes()
            .all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
    };
    if !headers.iter().all(|(_, value)| visible(value)) {
        warn!(service = %service.name, "The service credential is not a valid header value");
        return Err(ServiceProxyError::Upstream(format!(
            "The {} credential is not a valid header value",
            service.name
        )));
    }
    Ok(headers)
}

/// Holds the per-service HTTP clients and the ports a request resolves
/// through.
pub struct ServiceProxyGateway {
    pub(super) callers: Arc<SandboxCallers>,
    pub(super) access: Arc<ServiceAccess>,
    workspaces: Arc<dyn WorkspaceResolver>,
    workspace_credentials: Arc<dyn WorkspaceCredentialReader>,
    secrets: Arc<dyn SecretResolver>,
    clients: HashMap<String, reqwest::Client>,
    secret_refs: SecretRefs,
    /// Where each request's Task access decision is logged; `None` logs none.
    task_access: Option<Arc<crate::sandbox_access::SandboxAccesses>>,
}

/// Redirects are returned to the tool rather than followed, so the credential
/// only ever reaches the definition's own origin.
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "sets the timeouts the definition holds, and fails as `Client::new` would"
)]
fn http_client(service: &ServiceProxy, connect: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .read_timeout(service.limits.idle_timeout())
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(moatless_core::USER_AGENT)
        .build()
        .expect("the TLS backend initialises")
}

impl ServiceProxyGateway {
    pub(crate) fn new(
        callers: Arc<SandboxCallers>,
        access: Arc<ServiceAccess>,
        workspaces: Arc<dyn WorkspaceResolver>,
        workspace_credentials: Arc<dyn WorkspaceCredentialReader>,
        secrets: Arc<dyn SecretResolver>,
        timeouts: HttpStreamTimeouts,
    ) -> Self {
        let clients = access
            .services()
            .iter()
            .map(|service| (service.name.clone(), http_client(service, timeouts.connect)))
            .collect();
        Self {
            callers,
            access,
            workspaces,
            workspace_credentials,
            secrets,
            clients,
            secret_refs: SecretRefs::mounted(),
            task_access: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_secret_refs(mut self, secret_refs: SecretRefs) -> Self {
        self.secret_refs = secret_refs;
        self
    }

    /// Log each request's Task access decision through `task_access`.
    pub(crate) fn with_task_access(
        mut self,
        task_access: Option<Arc<crate::sandbox_access::SandboxAccesses>>,
    ) -> Self {
        self.task_access = task_access;
        self
    }

    /// Writes the decision-log line for a service-proxy request by `scope`,
    /// whichever `gate` it reached.
    pub(crate) async fn log_access(&self, gate: &'static str, scope: &SandboxScope) {
        if let Some(access) = &self.task_access {
            access
                .log(gate, scope, moatless_access::Operation::ServiceProxy)
                .await;
        }
    }

    pub(super) fn client(&self, service: &str) -> Option<&reqwest::Client> {
        self.clients.get(service)
    }

    /// The first half of a request's decision: the service `name` names, on
    /// for `scope`, and the decoded path the rules see. The caller reads the
    /// body within the service's limit before [`Self::authorize`].
    pub(crate) async fn admit(
        &self,
        scope: &SandboxScope,
        name: &str,
        path_and_query: &str,
    ) -> Result<(&ServiceProxy, NormalPath), ServiceProxyError> {
        let service = self
            .access
            .services()
            .get(name)
            .ok_or_else(|| ServiceProxyError::UnknownService(name.to_string()))?;
        self.check_enabled(scope, service).await?;
        // The rules see the decoded path while the upstream gets the raw one,
        // deliberately: an encoded `/` or `.` decodes into something a rule can
        // refuse, and re-encoding could change what the upstream reads.
        let path = NormalPath::parse(path_and_query)
            .map_err(|e| ServiceProxyError::BadPath(format!("Refused {path_and_query}: {e}")))?;
        Ok((service, path))
    }

    /// The second half: the rule that allows `method` on `path` with `body`,
    /// and the credential to inject.
    pub(crate) async fn authorize(
        &self,
        scope: &SandboxScope,
        zone: Option<&str>,
        service: &ServiceProxy,
        path: &NormalPath,
        method: &str,
        body: &[u8],
    ) -> Result<Decision, ServiceProxyError> {
        if body.len() > service.limits.request_body_bytes {
            return Err(ServiceProxyError::TooLarge(
                service.limits.request_body_bytes,
            ));
        }
        let rule = match service.rules.check(
            method,
            path,
            Caller {
                service_account: scope.service_account.as_deref(),
                user: Some(&scope.user),
                zone,
            },
            Some(body),
        ) {
            Verdict::Allow(rule) => rule,
            verdict => {
                let reason = match verdict {
                    Verdict::BodyRefused(rule) => format!("body_rule:{rule}"),
                    Verdict::QueryRefused(rule) => format!("query_rule:{rule}"),
                    _ => "no_rule".to_string(),
                };
                warn!(
                    proxy = "service",
                    service = %service.name,
                    sandbox_id = %scope.sandbox,
                    workspace_id = %scope.workspace,
                    method,
                    path = path.as_str(),
                    reason,
                    enforced = true,
                    "Proxy request outside its policy"
                );
                return Err(ServiceProxyError::Refused(format!(
                    "The {} service proxy allows no {method} {}: its rules in \
                     SERVICE_PROXIES_JSON list what it forwards",
                    service.name,
                    path.as_str()
                )));
            }
        };
        let secret = self.credential(scope, service).await?;
        Ok(Decision { rule, secret })
    }

    /// Refuses `service` unless `scope`'s Workspace has it on.
    async fn check_enabled(
        &self,
        scope: &SandboxScope,
        service: &ServiceProxy,
    ) -> Result<(), ServiceProxyError> {
        let enabled = self.access.enabled(&scope.workspace).await.map_err(|e| {
            warn!(error = %e, workspace_id = %scope.workspace, "Failed to read a workspace's service proxies");
            ServiceProxyError::Upstream("Failed to read the workspace".to_string())
        })?;
        if enabled.contains(&service.name) {
            return Ok(());
        }
        Err(ServiceProxyError::NotEnabled(format!(
            "Workspace {} does not use the {name} service proxy: an administrator must list \
             \"{name}\" in `services` in its entry in the deployment's `workspaces` values",
            scope.workspace,
            name = service.name,
        )))
    }

    /// The secret `service` presents for `scope`'s run-as identity, or the
    /// deployment's own when its definition names a `secretRef`.
    async fn credential(
        &self,
        scope: &SandboxScope,
        service: &ServiceProxy,
    ) -> Result<String, ServiceProxyError> {
        if let Some(reference) = &service.credential.secret_ref {
            return self.secret_refs.read(reference).await.map_err(|e| {
                warn!(error = %e, service = %service.name, secret = %reference.name, "Failed to read a service proxy's secretRef");
                ServiceProxyError::NoCredential(format!(
                    "The {} service proxy's secretRef {}/{} is not mounted into the backend",
                    service.name, reference.name, reference.key
                ))
            });
        }
        // An unreadable pin fails the request rather than falling back to the
        // actor's own secret, as `GetCredentials` refuses to.
        let pinned = resolve_workspace_credentials(
            Some(&self.workspace_credentials),
            Some(&scope.workspace),
        )
        .await
        .map_err(|e| {
            warn!(error = %e, workspace_id = %scope.workspace, "Failed to read the workspace credentials");
            ServiceProxyError::Upstream("Failed to read the workspace credentials".to_string())
        })?;
        let actor = resolve_task_actor(
            Some(&self.workspaces),
            Some(&scope.workspace),
            scope.run_as.as_deref(),
            &scope.user,
        )
        .await;
        let key = &service.credential.secret;
        resolve_brokered_secret(&actor, key, Some(&self.secrets), &pinned)
            .await
            .ok_or_else(|| {
                ServiceProxyError::NoCredential(format!(
                    "No {key} secret resolves for the {} service proxy: workspace {} pins none, \
                     and Moatless user {} has no user or global secret of that name",
                    service.name,
                    scope.workspace,
                    actor.user_id(),
                ))
            })
    }
}
