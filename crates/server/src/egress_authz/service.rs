//! The decision for one zone request: who sent it, which zone it runs in,
//! whether its Workspace may use that zone, and whether the zone lets it reach
//! its host.

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_core::egress_zones::{EgressZone, host_matches};
use moatless_core::sandbox_profiles::SandboxProfiles;
use moatless_core::service_proxies::Injection;
use moatless_workspace_types::config::WorkspaceConfig;
use tracing::{info, warn};

use super::network_secrets::{NetworkSecrets, SwapError};
use super::own_address::{IngressAddresses, OwnAddress, SystemResolver};
use super::pods::CachedPods;
use crate::proxy::caller::{CallerError, SandboxCallers, SandboxScope};
use crate::proxy::grants::EntryReader;
use crate::service_proxy::{ServiceProxyError, ServiceProxyGateway, injected_headers};

/// One request as the gateway's `CheckRequest` describes it.
#[derive(Debug, Clone)]
pub(crate) struct ZoneRequest {
    /// The authenticated name of the gateway that asks.
    pub gateway: String,
    /// The gateway passes the connection on as it came: a `CONNECT`, a TLS
    /// connection by its SNI, or plain HTTP by its Host.
    pub pass_through: bool,
    /// The gateway's `route` context extension: the host whose SNI chose the
    /// filter chain. `None` on the relay listener and on pass-through.
    pub route: Option<String>,
    /// The methods [`Self::route`] admits; `None` admits every method.
    pub route_methods: Option<Vec<String>>,
    /// [`Self::route`] is a host outside the team, from a host set: reads
    /// only, and no credential the pod sent but a placeholder bound to it.
    pub outside: bool,
    pub source: IpAddr,
    /// `:authority`, with or without a port, or a TLS `ClientHello`'s SNI.
    pub host: String,
    /// The port in [`Self::host`], else the gateway listener's.
    pub port: Option<u16>,
    /// Empty for a TLS `ClientHello`.
    pub method: String,
    pub path: String,
    /// Lowercase names, a repeated header's values joined with `,`.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// False when the gateway sent a prefix of the body, or none of it: the
    /// service route's body rules and size limit would judge the wrong bytes.
    pub body_complete: bool,
}

impl ZoneRequest {
    /// True iff the gateway passes the request on as it came, rather than
    /// terminating it: a `CONNECT`, or [`Self::pass_through`].
    pub fn forwarded(&self) -> bool {
        self.pass_through || self.method.eq_ignore_ascii_case("CONNECT")
    }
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
    #[error("No live sandbox pod has this request's source address")]
    UnknownCaller,
    #[error("This sandbox pod is terminating, so it reaches only the workspace bucket, not {host}")]
    Terminating { host: String },
    #[error("This sandbox's network profile is no egress zone")]
    NotZoned,
    #[error("The `{zone}` zone is served by the `{expected}` gateway, not `{gateway}`")]
    WrongGateway {
        zone: String,
        expected: String,
        gateway: String,
    },
    #[error("The request names no host: a TLS ClientHello without SNI, or HTTP without Host")]
    NoHostName,
    #[error("{0}")]
    Caller(CallerError),
    #[error(
        "Neither its `workspaces` entry nor a role default gives this Workspace the `{0}` profile"
    )]
    NotGranted(String),
    #[error("The `{zone}` zone does not reach {host}")]
    HostNotAllowed { zone: String, host: String },
    #[error("This connection's TLS server name is {route}, but its request names {host}")]
    HostNotRoute { route: String, host: String },
    #[error("Route {route} admits only {allowed}, not {method}")]
    MethodNotAllowed {
        route: String,
        method: String,
        allowed: String,
    },
    #[error(
        "{host} is a route of this zone, so it is reached only through the route, not a tunnel"
    )]
    RouteHostForwarded { host: String },
    #[error("{route} is outside the team, so it admits only GET and HEAD, not {method}")]
    OutsideMethod { route: String, method: String },
    #[error("{route} is outside the team, so it refuses a protocol upgrade")]
    OutsideUpgrade { route: String },
    #[error("{route} is outside the team, so its URL is at most {OUTSIDE_URL_MAX} bytes")]
    OutsideUrlTooLong { route: String },
    #[error(
        "{host} resolves to {address}, an address of this deployment's ingress load \
         balancer, which only a route of the zone reaches"
    )]
    IngressAddress { host: String, address: IpAddr },
    #[error("{host} does not resolve: {error}")]
    Unresolved { host: String, error: String },
    #[error("The ingress load balancer's addresses are not resolved yet")]
    IngressNotLoaded,
    #[error("The `{zone}` zone opens no tunnel to port {port}")]
    PortNotAllowed { zone: String, port: String },
    #[error(
        "The gateway sent an incomplete request body; its ext_authz filter needs \
         with_request_body with allow_partial_message false"
    )]
    IncompleteBody,
    #[error("{0}")]
    Service(ServiceProxyError),
    #[error("{0}")]
    Lookup(String),
    #[error("{0}")]
    Secret(SwapError),
}

impl Refusal {
    fn reason(&self) -> &'static str {
        match self {
            Self::UnknownCaller => "unknown_caller",
            Self::Terminating { .. } => "terminating",
            Self::NotZoned => "not_zoned",
            Self::WrongGateway { .. } => "wrong_gateway",
            Self::NoHostName => "no_host_name",
            Self::Caller(CallerError::Upstream(_)) | Self::Lookup(_) => "lookup_failed",
            Self::Caller(_) => "sandbox_gone",
            Self::NotGranted(_) => "not_granted",
            Self::HostNotAllowed { .. } => "host_not_allowed",
            Self::HostNotRoute { .. } => "host_not_route",
            Self::MethodNotAllowed { .. } => "method_not_allowed",
            Self::RouteHostForwarded { .. } => "route_host_forwarded",
            Self::PortNotAllowed { .. } => "port_not_allowed",
            Self::OutsideMethod { .. } => "outside_method",
            Self::OutsideUpgrade { .. } => "outside_upgrade",
            Self::OutsideUrlTooLong { .. } => "outside_url_too_long",
            Self::IngressAddress { .. } => "ingress_address",
            Self::Unresolved { .. } => "unresolved",
            Self::IngressNotLoaded => "ingress_not_loaded",
            Self::IncompleteBody => "incomplete_body",
            Self::Service(_) => "service_rule",
            Self::Secret(error) => error.outcome(),
        }
    }

    /// The network secret's key, never its value, when its placeholder was
    /// misused.
    fn secret_key(&self) -> Option<&str> {
        match self {
            Self::Secret(error) => error.key(),
            _ => None,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::Lookup(_)
            | Self::IngressNotLoaded
            | Self::Caller(CallerError::Upstream(_))
            | Self::Secret(SwapError::Lookup(_)) => 503,
            Self::Secret(
                SwapError::OutsideHeaders
                | SwapError::NotCredentialHeader(_)
                | SwapError::AmbiguousPath { .. },
            ) => 400,
            Self::Service(ServiceProxyError::NoCredential(_)) => 424,
            Self::Service(ServiceProxyError::UnknownService(_)) => 404,
            Self::Service(ServiceProxyError::TooLarge(_)) => 413,
            Self::Service(ServiceProxyError::BadPath(_)) | Self::IncompleteBody => 400,
            Self::MethodNotAllowed { .. } | Self::OutsideMethod { .. } => 405,
            Self::OutsideUrlTooLong { .. } => 414,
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
    profiles: SandboxProfiles,
    pods: Arc<CachedPods>,
    callers: Arc<dyn ZoneCallers>,
    grants: Arc<dyn EntryReader>,
    /// `None` refuses every `/proxy/{service}` route.
    services: Option<Arc<ServiceProxyGateway>>,
    /// `None` refuses every request that carries a network secret placeholder.
    network_secrets: Option<Arc<NetworkSecrets>>,
    /// The workspace bucket's host, which every zone may tunnel to: the
    /// sandbox's workspace sync calls it with credentials scoped to its task.
    storage_host: Option<String>,
    /// The addresses no forwarded connection reaches.
    ingress: Arc<IngressAddresses>,
}

/// The longest path and query an outside route forwards, so a URL carries
/// little out besides what a download names.
const OUTSIDE_URL_MAX: usize = 4096;

/// The headers an outside route drops, unless a network secret bound to its
/// host set them: credentials the pod sent, which may be an attacker's own.
const OUTSIDE_STRIPPED_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
    "api-key",
    "private-token",
    "x-goog-api-key",
];

/// The path prefix a zone gateway serves service proxies under.
const PROXY_PREFIX: &str = "/proxy/";

/// What a request turned out to be, filled as [`EgressAuthz::decide`] learns
/// it, for the log and the metric.
struct Seen {
    zone: Option<String>,
    sandbox: Option<SandboxScope>,
    /// The reason an observing zone let the request through anyway.
    observed: Option<&'static str>,
}

impl EgressAuthz {
    pub(crate) fn new(
        profiles: SandboxProfiles,
        pods: Arc<CachedPods>,
        callers: Arc<dyn ZoneCallers>,
        grants: Arc<dyn EntryReader>,
        services: Option<Arc<ServiceProxyGateway>>,
        network_secrets: Option<Arc<NetworkSecrets>>,
    ) -> Self {
        Self {
            profiles,
            pods,
            callers,
            grants,
            services,
            network_secrets,
            storage_host: None,
            ingress: Arc::new(IngressAddresses::new(Vec::new(), Arc::new(SystemResolver))),
        }
    }

    /// Refuses every forwarded connection to an address `ingress` holds.
    pub(crate) fn with_ingress(mut self, ingress: Arc<IngressAddresses>) -> Self {
        self.ingress = ingress;
        self
    }

    /// Lets every zone tunnel to `host` (see [`Self::storage_host`]).
    pub(crate) fn with_storage_host(mut self, host: Option<String>) -> Self {
        self.storage_host = host;
        self
    }

    /// Decides `request`, logging and counting a refusal once.
    pub(crate) async fn check(&self, request: &ZoneRequest) -> Verdict {
        let mut seen = Seen {
            zone: None,
            sandbox: None,
            observed: None,
        };
        let outcome = self.decide(request, &mut seen).await;
        // Before the caller is known, the gateway stands in for its zone.
        let zone = seen.zone.unwrap_or_else(|| request.gateway.clone());
        let host = host_only(&request.host).to_string();
        match outcome {
            Ok((headers, remove)) => {
                metrics::counter!(
                    "moatless_egress_authz_total",
                    "zone" => zone,
                    "outcome" => if seen.observed.is_some() { "observed" } else { "allow" }
                )
                .increment(1);
                Verdict::Allow { headers, remove }
            }
            Err(refusal) => {
                let (sandbox_id, workspace_id) = seen.sandbox.as_ref().map_or((None, None), |s| {
                    (Some(s.sandbox.as_str()), Some(s.workspace.as_str()))
                });
                warn!(
                    proxy = "egress_zone",
                    zone = %zone,
                    source = %request.source,
                    host,
                    port = request.port,
                    method = %request.method,
                    path = %request.path,
                    task_id = sandbox_id,
                    sandbox_id,
                    workspace_id,
                    reason = refusal.reason(),
                    network_secret = refusal.secret_key(),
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

    /// The headers to set and to drop on an allowed request; `seen` is filled
    /// for the refusal log. A zone admits a pod whose profile is its
    /// Workspace's granted one, or a role default when the grant names none.
    async fn decide(
        &self,
        request: &ZoneRequest,
        seen: &mut Seen,
    ) -> Result<(Vec<(String, String)>, Vec<String>), Refusal> {
        let pod = self
            .pods
            .live_at(request.source)
            .await
            .map_err(Refusal::Lookup)?
            .ok_or(Refusal::UnknownCaller)?;
        // Deliberately the pod's own profile rather than anything the gateway
        // says: one gateway serves several zones.
        let name = pod.network_profile.clone().ok_or(Refusal::NotZoned)?;
        let zone = self.profiles.zone(&name).ok_or(Refusal::NotZoned)?;
        seen.zone = Some(name.clone());
        if zone.gateway != request.gateway {
            return Err(Refusal::WrongGateway {
                zone: name,
                expected: zone.gateway.clone(),
                gateway: request.gateway.clone(),
            });
        }
        let scope = seen.sandbox.insert(
            self.callers
                .sandbox(&pod.sandbox_id)
                .await
                .map_err(Refusal::Caller)?,
        );
        let grant = self
            .grants
            .entry_for(&scope.workspace)
            .await
            .map_err(Refusal::Lookup)?;
        // The same rule `apply_profile` chose the pod's profile by, so a pod
        // whose grant changed since it started is refused.
        let admitted = match grant.as_ref().and_then(|g| g.profile.as_deref()) {
            Some(granted) => granted == name,
            None => self.profiles.role_defaults().contains(&name),
        };
        if !admitted {
            return Err(Refusal::NotGranted(name));
        }

        let host = host_only(&request.host);
        // The tunnel the shutdown flush needs and nothing more, deliberately:
        // the pod may have released its IP, and the bucket admits no request
        // without the credentials only the sandbox holds.
        if pod.terminating && !(request.forwarded() && self.is_storage_host(host)) {
            return Err(Refusal::Terminating {
                host: host.to_string(),
            });
        }
        if request.forwarded() {
            // Refused even when observing: no allowlist entry can match it.
            if host.is_empty() {
                return Err(Refusal::NoHostName);
            }
            // Also refused when observing: a route's `methods` and credentials
            // hold only on its route chain, which a tunnel would bypass.
            if reaches(zone, host) {
                return Err(Refusal::RouteHostForwarded {
                    host: host.to_string(),
                });
            }
            if let Some(refusal) = self.tunnel_refusal(zone, &name, request, host, grant.as_deref())
            {
                if !zone.observes(chrono::Utc::now().date_naive()) {
                    return Err(refusal);
                }
                seen.observed = Some(refusal.reason());
            }
            // Refused even when observing, and after the allowlist so a
            // refused name is never looked up. Only a route reaches the load
            // balancer, because there the gateway sets `Host` and SNI itself.
            self.ingress
                .check(host)
                .await
                .map_err(|refusal| match refusal {
                    OwnAddress::NotLoaded => Refusal::IngressNotLoaded,
                    OwnAddress::Unresolved(error) => Refusal::Unresolved {
                        host: host.to_string(),
                        error,
                    },
                    OwnAddress::Ingress(address) => Refusal::IngressAddress {
                        host: host.to_string(),
                        address,
                    },
                })?;
        } else if let Some(route) = &request.route {
            // Deliberately checked before the swap: `NetworkSecrets::swap`
            // binds on Host, so a mismatch would send Host's secret to the
            // route's upstream.
            if !host.eq_ignore_ascii_case(route) {
                return Err(Refusal::HostNotRoute {
                    route: route.clone(),
                    host: host.to_string(),
                });
            }
            if !reaches(zone, host) {
                return Err(Refusal::HostNotAllowed {
                    zone: name,
                    host: host.to_string(),
                });
            }
            if request.outside {
                refuse_outside(route, request)?;
            }
            if let Some(allowed) = &request.route_methods
                && !allowed.contains(&request.method)
            {
                return Err(Refusal::MethodNotAllowed {
                    route: route.clone(),
                    method: request.method.clone(),
                    allowed: allowed.join(", "),
                });
            }
        } else if host.eq_ignore_ascii_case(&zone.gateway_host)
            && request.path.starts_with(PROXY_PREFIX)
        {
            self.refuse_service_route_secrets(&name, scope, request)?;
            return self.service_route(&name, scope, request).await;
        } else {
            return Err(Refusal::HostNotAllowed {
                zone: name,
                host: host.to_string(),
            });
        }
        // No network secret on a forwarded request: a tunnel's headers never
        // reach the gateway, and plain HTTP would carry the secret in clear.
        let swap = if request.forwarded() {
            super::network_secrets::Swap::default()
        } else {
            self.swap_secrets(&name, zone, scope, request).await?
        };
        info!(
            proxy = "egress_zone",
            zone = %name,
            sandbox_id = %scope.sandbox,
            workspace_id = %scope.workspace,
            host,
            port = request.port,
            method = %request.method,
            path = %request.path,
            network_secrets = ?swap.keys,
            outside = request.outside,
            would_refuse = seen.observed,
            "Allowed an egress zone request"
        );
        let remove = if request.outside {
            stripped(&swap.headers)
        } else {
            Vec::new()
        };
        Ok((swap.headers, remove))
    }

    /// Why `zone` would refuse to forward a request to `host`, or `None` when it
    /// allows one: an allowed port, and an allowed, granted or storage host.
    fn tunnel_refusal(
        &self,
        zone: &EgressZone,
        name: &str,
        request: &ZoneRequest,
        host: &str,
        grant: Option<&WorkspaceConfig>,
    ) -> Option<Refusal> {
        if !request
            .port
            .is_some_and(|port| zone.allowed_ports.contains(&port))
        {
            return Some(Refusal::PortNotAllowed {
                zone: name.to_string(),
                port: request
                    .port
                    .map_or_else(|| "(none)".to_string(), |p| p.to_string()),
            });
        }
        let granted = grant
            .filter(|g| g.profile.as_deref() == Some(name))
            .is_some_and(|g| g.egress_hosts.iter().any(|p| host_matches(p, host)));
        (!(zone.allows_host(host) || granted || self.is_storage_host(host))).then(|| {
            Refusal::HostNotAllowed {
                zone: name.to_string(),
                host: host.to_string(),
            }
        })
    }

    fn is_storage_host(&self, host: &str) -> bool {
        self.storage_host
            .as_deref()
            .is_some_and(|storage| storage.eq_ignore_ascii_case(host))
    }

    /// The headers that carry a network secret, with its value in place of
    /// its placeholder. Counted in `moatless_network_secret_total` whenever a
    /// placeholder is seen or a caller's own credential refused.
    async fn swap_secrets(
        &self,
        zone: &str,
        egress: &EgressZone,
        scope: &SandboxScope,
        request: &ZoneRequest,
    ) -> Result<super::network_secrets::Swap, Refusal> {
        let outcome = match &self.network_secrets {
            Some(secrets) => secrets.swap(scope, egress, request).await,
            None => NetworkSecrets::refuse_any(request),
        }
        // Not on an outside route: `stripped` drops a caller's credential
        // headers there, so none reaches the upstream past the rules.
        .and_then(|swap| {
            if request.outside {
                return Ok(swap);
            }
            super::network_secrets::caller_credential(egress, request).map(|()| swap)
        });
        let label = match &outcome {
            Ok(None) => return Ok(Default::default()),
            Ok(Some(_)) => "swapped",
            Err(error) => error.outcome(),
        };
        count_network_secret(zone, label);
        outcome
            .map(Option::unwrap_or_default)
            .map_err(Refusal::Secret)
    }

    /// Refuses a placeholder on a `/proxy/{service}` request, counted as
    /// [`Self::swap_secrets`] counts one.
    fn refuse_service_route_secrets(
        &self,
        zone: &str,
        scope: &SandboxScope,
        request: &ZoneRequest,
    ) -> Result<(), Refusal> {
        let outcome = match &self.network_secrets {
            Some(secrets) => secrets.refuse_on_service_route(scope, request),
            None => NetworkSecrets::refuse_any(request).map(drop),
        };
        if let Err(error) = &outcome {
            count_network_secret(zone, error.outcome());
        }
        outcome.map_err(Refusal::Secret)
    }

    /// A `/proxy/{service}/…` request, checked by the service proxy's own
    /// rules; the gateway forwards it with the credential headers returned.
    async fn service_route(
        &self,
        zone: &str,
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
        services.log_access("zone_relay", scope).await;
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
            .authorize(
                scope,
                Some(zone),
                service,
                &path,
                &request.method,
                &request.body,
            )
            .await
            .map_err(Refusal::Service)?;
        let headers = injected_headers(service, &decision.secret).map_err(Refusal::Service)?;
        Ok((headers.clone(), dropped(&headers)))
    }
}

fn count_network_secret(zone: &str, outcome: &'static str) {
    metrics::counter!(
        "moatless_network_secret_total",
        "zone" => zone.to_string(),
        "outcome" => outcome
    )
    .increment(1);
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

/// Refuses what an outside route never forwards: a method but `GET` and
/// `HEAD`, an upgrade, or a long URL. Userinfo in the authority never gets
/// here: `HostNotRoute` refuses it, as a `Host` other than the route.
fn refuse_outside(route: &str, request: &ZoneRequest) -> Result<(), Refusal> {
    if !matches!(request.method.as_str(), "GET" | "HEAD") {
        return Err(Refusal::OutsideMethod {
            route: route.to_string(),
            method: request.method.clone(),
        });
    }
    let upgrade = request.headers.iter().any(|(name, value)| {
        name == "upgrade"
            || name == "connection"
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    });
    if upgrade {
        return Err(Refusal::OutsideUpgrade {
            route: route.to_string(),
        });
    }
    if request.path.len() > OUTSIDE_URL_MAX {
        return Err(Refusal::OutsideUrlTooLong {
            route: route.to_string(),
        });
    }
    Ok(())
}

/// [`OUTSIDE_STRIPPED_HEADERS`] less those `set` carries: Envoy may apply a
/// removal after a set.
fn stripped(set: &[(String, String)]) -> Vec<String> {
    OUTSIDE_STRIPPED_HEADERS
        .iter()
        .filter(|name| !set.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)))
        .map(|name| (*name).to_string())
        .collect()
}

/// `host` without a `:port` or a root `.`, an IPv6 literal's brackets kept.
/// The dot is dropped so `registry.example.com.` is the route host it resolves
/// to, rather than a name that tunnels past the route's chain.
pub(super) fn host_only(host: &str) -> &str {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !name.ends_with(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    };
    name.strip_suffix('.').unwrap_or(name)
}

/// True iff `zone` terminates TLS for `host`.
fn reaches(zone: &EgressZone, host: &str) -> bool {
    zone.host_aliases
        .iter()
        .any(|alias| alias.eq_ignore_ascii_case(host))
}

#[cfg(test)]
mod tests;
