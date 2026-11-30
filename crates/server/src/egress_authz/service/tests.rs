//! The zone decision against fake pods, Sandboxes and grants.

use moatless_core::workspace_identity_grants::WorkspaceIdentityGrant;
use moatless_sandbox_k8s::sandbox_resources::SandboxPod;
use moatless_types::attribution::Attribution;

use super::super::pods::SandboxPods;
use super::*;

const SANDBOX_IP: &str = "10.0.1.5";
/// A pod on the `user` profile, a shared-gateway zone.
const USER_IP: &str = "10.0.1.7";

struct Pods;

#[async_trait]
impl SandboxPods for Pods {
    async fn running_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String> {
        Ok(match ip.to_string().as_str() {
            SANDBOX_IP => Some(SandboxPod {
                sandbox_id: "task-1".into(),
                network_profile: Some("smoke".into()),
            }),
            "10.0.1.6" => Some(SandboxPod {
                sandbox_id: "task-2".into(),
                network_profile: Some("sealed-egress".into()),
            }),
            USER_IP => Some(SandboxPod {
                sandbox_id: "task-3".into(),
                network_profile: Some("user".into()),
            }),
            _ => None,
        })
    }
}

struct Callers;

#[async_trait]
impl ZoneCallers for Callers {
    async fn sandbox(&self, sandbox_id: &str) -> Result<SandboxScope, CallerError> {
        Ok(SandboxScope {
            sandbox: sandbox_id.to_string(),
            token_user: "user-1".into(),
            user: "user-1".into(),
            workspace: format!("ws-{sandbox_id}"),
            run_as: None,
            service_account: None,
            attribution: Attribution::default(),
            task: Some(sandbox_id.to_string()),
        })
    }
}

struct Grants(Option<WorkspaceIdentityGrant>);

#[async_trait]
impl GrantReader for Grants {
    async fn grant_for(&self, _: &str) -> Result<Option<WorkspaceIdentityGrant>, String> {
        Ok(self.0.clone())
    }
}

fn zones() -> EgressZones {
    let zones = r#"{"smoke":{"gatewayHost":"smoke-gateway","clusterIp":"172.20.200.10",
            "hostAliases":["api.example.com"],"caConfigMap":"ca","privileged":true},
        "user":{"gatewayHost":"shared-gateway","clusterIp":"172.20.0.51",
            "proxyUrl":"http://shared-gateway:3128","sharedGateway":true,"dns":true,
            "allowedHosts":[".github.com","pypi.org"]}}"#;
    EgressZones::from_env(|key| match key {
        "SANDBOX_EGRESS_ZONES" => Some(zones.to_string()),
        "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".into()),
        "EGRESS_AUTHZ_TOKEN" => Some("t".into()),
        _ => None,
    })
    .unwrap()
}

/// A grant on the `smoke` profile naming `zone`.
fn authz(zone: Option<&'static str>) -> EgressAuthz {
    authz_with(Some(WorkspaceIdentityGrant {
        network_profile: Some("smoke".into()),
        zone: zone.map(str::to_string),
        ..Default::default()
    }))
}

fn authz_with(grant: Option<WorkspaceIdentityGrant>) -> EgressAuthz {
    EgressAuthz::new(
        zones(),
        CachedPods::new(Arc::new(Pods)),
        Arc::new(Callers),
        Arc::new(Grants(grant)),
        None,
    )
}

fn request(source: &str, host: &str, path: &str) -> ZoneRequest {
    ZoneRequest {
        zone: Some("smoke".into()),
        source: source.parse().unwrap(),
        host: host.into(),
        port: None,
        method: "GET".into(),
        path: path.into(),
        body: Vec::new(),
        body_complete: true,
    }
}

/// A `CONNECT` from the shared zone gateway, which names no zone.
fn connect(source: &str, authority: &str) -> ZoneRequest {
    ZoneRequest {
        zone: None,
        source: source.parse().unwrap(),
        host: authority.into(),
        port: authority.rsplit_once(':').and_then(|(_, p)| p.parse().ok()),
        method: "CONNECT".into(),
        path: String::new(),
        body: Vec::new(),
        body_complete: true,
    }
}

fn allowed(verdict: Verdict) -> bool {
    verdict
        == Verdict::Allow {
            headers: vec![],
            remove: vec![],
        }
}

fn denied(verdict: Verdict) -> (u16, String) {
    match verdict {
        Verdict::Deny { status, message } => (status, message),
        Verdict::Allow { .. } => panic!("expected a refusal"),
    }
}

#[tokio::test]
async fn a_granted_sandbox_reaches_a_zone_host_and_nothing_else() {
    let authz = authz(Some("smoke"));
    assert_eq!(
        authz
            .check(&request(SANDBOX_IP, "API.example.com:443", "/v1"))
            .await,
        Verdict::Allow {
            headers: vec![],
            remove: vec![]
        }
    );
    let (status, message) = denied(authz.check(&request(SANDBOX_IP, "example.com", "/")).await);
    assert_eq!(status, 403);
    assert!(message.contains("does not reach example.com"), "{message}");
}

#[tokio::test]
async fn an_unknown_ip_or_another_profile_is_refused() {
    let authz = authz(Some("smoke"));
    let (_, message) = denied(
        authz
            .check(&request("10.0.9.9", "api.example.com", "/"))
            .await,
    );
    assert!(message.contains("No Running sandbox pod"), "{message}");
    let (_, message) = denied(
        authz
            .check(&request("10.0.1.6", "api.example.com", "/"))
            .await,
    );
    assert!(message.contains("not the `smoke` zone"), "{message}");
    let mut other_zone = request(SANDBOX_IP, "api.example.com", "/");
    other_zone.zone = Some("prod".into());
    let (_, message) = denied(authz.check(&other_zone).await);
    assert!(message.contains("does not define"), "{message}");
}

#[tokio::test]
async fn a_workspace_without_the_zone_in_its_grant_is_refused() {
    let (_, message) = denied(
        authz(None)
            .check(&request(SANDBOX_IP, "api.example.com", "/"))
            .await,
    );
    assert!(
        message.contains("gives this Workspace the `smoke` zone"),
        "{message}"
    );
}

#[tokio::test]
async fn a_service_route_without_service_proxies_is_refused() {
    let (_, message) = denied(
        authz(Some("smoke"))
            .check(&request(
                SANDBOX_IP,
                "smoke-gateway",
                "/proxy/grafana/api/health",
            ))
            .await,
    );
    assert!(message.contains("serves no service proxies"), "{message}");
}

#[tokio::test]
async fn a_service_route_with_an_incomplete_body_is_refused() {
    let mut partial = request(SANDBOX_IP, "smoke-gateway", "/proxy/grafana/api/health");
    partial.body_complete = false;
    let (status, message) = denied(authz(Some("smoke")).check(&partial).await);
    assert_eq!(status, 400);
    assert!(message.contains("with_request_body"), "{message}");
}

#[tokio::test]
async fn a_shared_zone_tunnels_to_an_allowed_host_without_a_grant() {
    let authz = authz_with(None);
    assert!(allowed(
        authz.check(&connect(USER_IP, "pypi.org:443")).await
    ));
    assert!(allowed(
        authz.check(&connect(USER_IP, "API.GitHub.com:443")).await
    ));
    assert!(allowed(
        authz.check(&connect(USER_IP, "github.com:443")).await
    ));
}

#[tokio::test]
async fn a_shared_zone_refuses_another_host_or_port() {
    let authz = authz_with(None);
    let (status, message) = denied(authz.check(&connect(USER_IP, "example.com:443")).await);
    assert_eq!(status, 403);
    assert!(
        message.contains("`user` zone does not reach example.com"),
        "{message}"
    );
    let (_, message) = denied(authz.check(&connect(USER_IP, "pypi.org:22")).await);
    assert!(message.contains("port 22"), "{message}");
    let (_, message) = denied(authz.check(&connect(USER_IP, "evilgithub.com:443")).await);
    assert!(message.contains("does not reach"), "{message}");
}

#[tokio::test]
async fn a_grant_adds_egress_hosts_to_its_own_zone_only() {
    let grant = |profile: &str| {
        authz_with(Some(WorkspaceIdentityGrant {
            network_profile: Some(profile.into()),
            egress_hosts: vec![".example.com".into()],
            ..Default::default()
        }))
    };
    assert!(allowed(
        grant("user")
            .check(&connect(USER_IP, "api.example.com:443"))
            .await
    ));
    denied(
        grant("smoke")
            .check(&connect(USER_IP, "api.example.com:443"))
            .await,
    );
}

#[tokio::test]
async fn the_shared_gateway_refuses_a_privileged_or_unzoned_pod() {
    let authz = authz(Some("smoke"));
    let (_, message) = denied(authz.check(&connect(SANDBOX_IP, "pypi.org:443")).await);
    assert!(message.contains("shared zone gateway"), "{message}");
    let (_, message) = denied(authz.check(&connect("10.0.1.6", "pypi.org:443")).await);
    assert!(message.contains("shared zone gateway"), "{message}");
}

#[tokio::test]
async fn a_privileged_zone_still_needs_its_grant_for_a_tunnel() {
    let mut tunnel = connect(SANDBOX_IP, "api.example.com:443");
    tunnel.zone = Some("smoke".into());
    let (_, message) = denied(authz_with(None).check(&tunnel).await);
    assert!(
        message.contains("gives this Workspace the `smoke` zone"),
        "{message}"
    );
}

#[tokio::test]
async fn a_zones_own_gateway_needs_the_grant_even_when_not_privileged() {
    let mut on_own_gateway = connect(USER_IP, "pypi.org:443");
    on_own_gateway.zone = Some("user".into());
    let (_, message) = denied(authz_with(None).check(&on_own_gateway).await);
    assert!(
        message.contains("gives this Workspace the `user` zone"),
        "{message}"
    );
}

#[test]
fn a_host_loses_its_port_but_not_an_ipv6_literal() {
    assert_eq!(host_only("api.example.com:443"), "api.example.com");
    assert_eq!(host_only("api.example.com"), "api.example.com");
    assert_eq!(host_only("[::1]:443"), "[::1]");
    assert_eq!(host_only("[::1]"), "[::1]");
}

#[test]
fn a_credential_header_keeps_its_slot_and_the_rest_are_dropped() {
    let bearer = vec![("authorization".to_string(), "Bearer s".to_string())];
    assert_eq!(dropped(&bearer), ["cookie"]);
    let custom = vec![("X-Api-Key".to_string(), "s".to_string())];
    assert_eq!(dropped(&custom), ["authorization", "cookie"]);
}
