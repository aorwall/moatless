//! The decision for one zone request: who sent it, whether their Workspace
//! holds the zone, and whether the zone lets it reach its host.

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_core::egress_zones::{EgressZone, EgressZones};
use moatless_core::service_proxies::Injection;
use tracing::{info, warn};

use super::pods::CachedPods;
use crate::proxy::caller::{CallerError, SandboxCallers, SandboxScope};
use crate::proxy::grants::GrantReader;
use crate::service_proxy::{ServiceProxyError, ServiceProxyGateway, injected_headers};

/// One request as the gateway's `CheckRequest` describes it.
#[derive(Debug, Clone)]
pub(crate) struct ZoneRequest {
    /// The gateway's `zone` context extension.
    pub zone: String,
    pub source: IpAddr,
    /// `:authority`, with or without a port.
    pub host: String,
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    /// False when the gateway sent a prefix of the body, or none of it: the
    /// service route's body rules and size limit would judge the wrong bytes.
    pub body_complete: bool,
}

/// What the gateway does with the request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Forward it, setting `headers` and dropping `remove` on the way.
    Allow {
        headers: Vec<(String, String)>,
        remove: Vec<String>,
    },
    /// Answer it with `status`; `message` goes to the tool.
    Deny { status: u16, message: String },
}

/// Why a request was refused, as the `outcome` label of
/// `moatless_egress_authz_total` names it.
#[derive(Debug, thiserror::Error)]
enum Refusal {
    #[error("The gateway names zone `{0}`, which SANDBOX_EGRESS_ZONES does not define")]
    UnknownZone(String),
    #[error("No Running sandbox pod has this request's source address")]
    UnknownCaller,
    #[error("This sandbox's network profile is not the `{0}` zone")]
    WrongProfile(String),
    #[error("{0}")]
    Caller(CallerError),
    #[error("No WORKSPACE_IDENTITY_GRANTS entry gives this Workspace the `{0}` zone")]
    NotGranted(String),
    #[error("The `{zone}` zone does not reach {host}")]
    HostNotAllowed { zone: String, host: String },
    #[error(
        "The gateway sent an incomplete request body; its ext_authz filter needs \
         with_request_body with allow_partial_message false"
    )]
    IncompleteBody,
    #[error("{0}")]
    Service(ServiceProxyError),
    #[error("{0}")]
    Lookup(String),
}

impl Refusal {
    fn reason(&self) -> &'static str {
        match self {
            Self::UnknownZone(_) => "unknown_zone",
            Self::UnknownCaller => "unknown_caller",
            Self::WrongProfile(_) => "wrong_profile",
            Self::Caller(CallerError::Upstream(_)) | Self::Lookup(_) => "lookup_failed",
            Self::Caller(_) => "sandbox_gone",
            Self::NotGranted(_) => "not_granted",
            Self::HostNotAllowed { .. } => "host_not_allowed",
            Self::IncompleteBody => "incomplete_body",
            Self::Service(_) => "service_rule",
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::Lookup(_) | Self::Caller(CallerError::Upstream(_)) => 503,
            Self::Service(ServiceProxyError::NoCredential(_)) => 424,
            Self::Service(ServiceProxyError::UnknownService(_)) => 404,
            Self::Service(ServiceProxyError::TooLarge(_)) => 413,
            Self::Service(ServiceProxyError::BadPath(_)) | Self::IncompleteBody => 400,
            _ => 403,
        }
    }
}

/// Reads the Sandbox a zone pod runs, without a task token.
#[async_trait]
pub(crate) trait ZoneCallers: Send + Sync {
    async fn sandbox(&self, sandbox_id: &str) -> Result<SandboxScope, CallerError>;
}

#[async_trait]
impl ZoneCallers for SandboxCallers {
    async fn sandbox(&self, sandbox_id: &str) -> Result<SandboxScope, CallerError> {
        Self::sandbox(self, sandbox_id).await
    }
}

/// Answers each zone gateway's checks.
pub(crate) struct EgressAuthz {
    zones: EgressZones,
    pods: CachedPods,
    callers: Arc<dyn ZoneCallers>,
    grants: Arc<dyn GrantReader>,
    /// `None` refuses every `/proxy/{service}` route.
    services: Option<Arc<ServiceProxyGateway>>,
}

/// The path prefix a zone gateway serves service proxies under.
const PROXY_PREFIX: &str = "/proxy/";

impl EgressAuthz {
    pub(crate) fn new(
        zones: EgressZones,
        pods: CachedPods,
        callers: Arc<dyn ZoneCallers>,
        grants: Arc<dyn GrantReader>,
        services: Option<Arc<ServiceProxyGateway>>,
    ) -> Self {
        Self {
            zones,
            pods,
            callers,
            grants,
            services,
        }
    }

    /// Decides `request`, logging and counting a refusal once.
    pub(crate) async fn check(&self, request: &ZoneRequest) -> Verdict {
        let mut sandbox = None;
        let outcome = self.decide(request, &mut sandbox).await;
        let zone = request.zone.clone();
        let host = host_only(&request.host).to_string();
        match outcome {
            Ok((headers, remove)) => {
                metrics::counter!(
                    "moatless_egress_authz_total",
                    "zone" => zone,
                    "outcome" => "allow"
                )
                .increment(1);
                Verdict::Allow { headers, remove }
            }
            Err(refusal) => {
                let (sandbox_id, workspace_id) =
                    sandbox.as_ref().map_or((None, None), |s: &SandboxScope| {
                        (Some(s.sandbox.as_str()), Some(s.workspace.as_str()))
                    });
                warn!(
                    proxy = "egress_zone",
                    zone = %request.zone,
                    source = %request.source,
                    host,
                    method = %request.method,
                    path = %request.path,
                    task_id = sandbox_id,
                    sandbox_id,
                    workspace_id,
                    reason = refusal.reason(),
                    "Refused an egress zone request"
                );
                metrics::counter!(
                    "moatless_egress_authz_total",
                    "zone" => zone,
                    "outcome" => refusal.reason()
                )
                .increment(1);
                Verdict::Deny {
                    status: refusal.status(),
                    message: refusal.to_string(),
                }
            }
        }
    }

    /// The headers to set and to drop on an allowed request. `sandbox` is
    /// filled as soon as the caller is known, for the refusal log.
    async fn decide(
        &self,
        request: &ZoneRequest,
        sandbox: &mut Option<SandboxScope>,
    ) -> Result<(Vec<(String, String)>, Vec<String>), Refusal> {
        let zone = self
            .zones
            .get(&request.zone)
            .ok_or_else(|| Refusal::UnknownZone(request.zone.clone()))?;
        let pod = self
            .pods
            .running_at(request.source)
            .await
            .map_err(Refusal::Lookup)?
            .ok_or(Refusal::UnknownCaller)?;
        if pod.network_profile.as_deref() != Some(request.zone.as_str()) {
            return Err(Refusal::WrongProfile(request.zone.clone()));
        }
        let scope = sandbox.insert(
            self.callers
                .sandbox(&pod.sandbox_id)
                .await
                .map_err(Refusal::Caller)?,
        );
        let grant = self
            .grants
            .grant_for(&scope.workspace)
            .await
            .map_err(Refusal::Lookup)?;
        if grant.and_then(|g| g.zone).as_deref() != Some(request.zone.as_str()) {
            return Err(Refusal::NotGranted(request.zone.clone()));
        }

        let host = host_only(&request.host);
        if host.eq_ignore_ascii_case(&zone.gateway_host) && request.path.starts_with(PROXY_PREFIX) {
            return self.service_route(scope, request).await;
        }
        if reaches(zone, host) {
            info!(
                proxy = "egress_zone",
                zone = %request.zone,
                sandbox_id = %scope.sandbox,
                workspace_id = %scope.workspace,
                host,
                method = %request.method,
                path = %request.path,
                "Allowed an egress zone request"
            );
            return Ok((Vec::new(), Vec::new()));
        }
        Err(Refusal::HostNotAllowed {
            zone: request.zone.clone(),
            host: host.to_string(),
        })
    }

    /// A `/proxy/{service}/…` request, checked by the service proxy's own
    /// rules; the gateway forwards it with the credential headers returned.
    async fn service_route(
        &self,
        scope: &SandboxScope,
        request: &ZoneRequest,
    ) -> Result<(Vec<(String, String)>, Vec<String>), Refusal> {
        if !request.body_complete {
            return Err(Refusal::IncompleteBody);
        }
        let services = self.services.as_deref().ok_or_else(|| {
            Refusal::Service(ServiceProxyError::NotEnabled(
                "This backend serves no service proxies to egress zones".to_string(),
            ))
        })?;
        let rest = request.path.strip_prefix(PROXY_PREFIX).unwrap_or_default();
        let (name, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (service, path) = services
            .admit(scope, name, &format!("/{path}"))
            .await
            .map_err(Refusal::Service)?;
        // Envoy adds headers; it cannot put a credential in the URL.
        if matches!(service.credential.inject, Injection::Query { .. }) {
            return Err(Refusal::Service(ServiceProxyError::NotEnabled(format!(
                "{} takes its credential in the query string, which a zone gateway cannot add",
                service.name
            ))));
        }
        let decision = services
            .authorize(scope, service, &path, &request.method, &request.body)
            .await
            .map_err(Refusal::Service)?;
        let headers = injected_headers(service, &decision.secret).map_err(Refusal::Service)?;
        Ok((headers.clone(), dropped(&headers)))
    }
}

/// The relay's task token and the pod's cookies, unless a credential header
/// replaces them: Envoy may apply a removal after a set.
fn dropped(set: &[(String, String)]) -> Vec<String> {
    ["authorization", "cookie"]
        .into_iter()
        .filter(|name| !set.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)))
        .map(str::to_string)
        .collect()
}

/// `host` without a `:port`, an IPv6 literal's brackets kept.
fn host_only(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port)) if !name.ends_with(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    }
}

/// True iff `zone` terminates TLS for `host`.
fn reaches(zone: &EgressZone, host: &str) -> bool {
    zone.host_aliases
        .iter()
        .any(|alias| alias.eq_ignore_ascii_case(host))
}

#[cfg(test)]
mod tests;
