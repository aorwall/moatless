//! The zone decision against fake pods, Sandboxes and grants.

use moatless_sandbox_k8s::sandbox_resources::SandboxPod;
use moatless_types::attribution::Attribution;
use moatless_workspace_types::config::WorkspaceConfig;

use super::super::pods::SandboxPods;
use super::*;

const SANDBOX_IP: &str = "10.0.1.5";
/// A pod on the `user` profile, a shared-gateway zone.
const USER_IP: &str = "10.0.1.7";
/// A pod on the `audit` profile, a shared-gateway zone that observes.
const AUDIT_IP: &str = "10.0.1.8";
/// A pod on the `team` profile, a shared-gateway zone no role defaults to.
const TEAM_IP: &str = "10.0.1.10";
/// A terminating pod on the `user` profile.
const TERMINATING_IP: &str = "10.0.1.11";
/// A pod on the `open` profile, a shared-gateway zone that allows any host.
const OPEN_IP: &str = "10.0.1.12";

struct Pods;

#[async_trait]
impl SandboxPods for Pods {
    async fn live_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String> {
        Ok(match ip.to_string().as_str() {
            SANDBOX_IP => Some(SandboxPod {
                uid: ip.to_string(),
                sandbox_id: "task-1".into(),
                network_profile: Some("smoke".into()),
                terminating: false,
            }),
            "10.0.1.6" => Some(SandboxPod {
                uid: ip.to_string(),
                sandbox_id: "task-2".into(),
                network_profile: Some("sealed-egress".into()),
                terminating: false,
            }),
            USER_IP => Some(SandboxPod {
                uid: ip.to_string(),
                sandbox_id: "task-3".into(),
                network_profile: Some("user".into()),
                terminating: false,
            }),
            AUDIT_IP => Some(SandboxPod {
                uid: ip.to_string(),
                sandbox_id: "task-4".into(),
                network_profile: Some("audit".into()),
                terminating: false,
            }),
            TEAM_IP => Some(SandboxPod {
                uid: ip.to_string(),
                sandbox_id: "task-5".into(),
                network_profile: Some("team".into()),
                terminating: false,
            }),
            TERMINATING_IP => Some(SandboxPod {
                uid: ip.to_string(),
                sandbox_id: "task-6".into(),
                network_profile: Some("user".into()),
                terminating: true,
            }),
            OPEN_IP => Some(SandboxPod {
                uid: ip.to_string(),
                sandbox_id: "task-7".into(),
                network_profile: Some("open".into()),
                terminating: false,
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

struct Grants(Option<WorkspaceConfig>);

#[async_trait]
impl EntryReader for Grants {
    async fn entry_for(&self, _: &str) -> Result<Option<std::sync::Arc<WorkspaceConfig>>, String> {
        Ok(self.0.clone().map(std::sync::Arc::new))
    }
}

/// `smoke` is sealed, `user` and `audit` are role defaults, `team` and `open`
/// are not.
fn zones() -> SandboxProfiles {
    let shared = |extra: &str| {
        format!(
            r#"{{"gateway":"shared","gatewayHost":"shared-gateway","clusterIp":"172.20.0.51",
            "proxyUrl":"http://shared-gateway:3128"{extra}}}"#
        )
    };
    let profiles = format!(
        r#"{{"smoke":{{"serviceAccount":"s","zone":{{"gateway":"smoke","gatewayHost":"smoke-gateway",
            "clusterIp":"172.20.200.10","hostAliases":["api.example.com","other.example.com"],
            "caConfigMap":"ca","sealed":true,"routeSecrets":[
              {{"host":"api.example.com","key":"EDSO_LIVE_API_KEY","secretRef":{{"name":"net","key":"LIVE"}}}},
              {{"host":"api.example.com","key":"EDSO_TEST_API_KEY","secretRef":{{"name":"net","key":"TEST"}},
                "rules":[{{"methods":["GET"],"path":"/**"}}]}},
              {{"host":"api.example.com","key":"LINEAR_API_KEY","secretRef":{{"name":"net","key":"LINEAR"}}}},
              {{"host":"api.example.com","key":"GRAPHQL_KEY","secretRef":{{"name":"net","key":"GRAPHQL"}},
                "rules":[{{"methods":["POST"],"path":"/graphql/**"}}]}},
              {{"host":"api.example.com","key":"DS_KEY","secretRef":{{"name":"net","key":"DS"}},
                "rules":[{{"methods":["POST"],"path":"/api/ds/query",
                           "body":{{"pointer":"/queries/*/datasource/uid","oneOf":["prometheus","loki"]}}}},
                         {{"methods":["GET"],"path":"/api/search",
                           "query":{{"param":"type","oneOf":["dash-db"]}}}}]}},
              {{"host":"other.example.com","key":"OTHER_KEY","secretRef":{{"name":"net","key":"OTHER"}}}}]}}}},
        "user":{{"serviceAccount":"u","zone":{}}},
        "audit":{{"serviceAccount":"a","zone":{}}},
        "team":{{"serviceAccount":"t","zone":{}}},
        "open":{{"serviceAccount":"o","zone":{}}}}}"#,
        shared(r#","dns":"cluster","allowedHosts":[".github.com","pypi.org"]"#),
        shared(
            r#","observe":true,"allowedHosts":["pypi.org","registry.example.com"],
            "hostAliases":["registry.example.com"],"caConfigMap":"ca""#
        ),
        shared(r#","allowedHosts":["pypi.org"]"#),
        shared(r#","allowAnyHost":true,"hostAliases":["registry.example.com"],"caConfigMap":"ca""#),
    );
    SandboxProfiles::from_env(|key| match key {
        "SANDBOX_PROFILES" => Some(profiles.clone()),
        "SANDBOX_ROLE_DEFAULTS" => Some(r#"{"admin":"audit","user":"user"}"#.into()),
        "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".into()),
        "EGRESS_AUTHZ_TOKEN" => Some("t".into()),
        _ => None,
    })
    .unwrap()
}

/// A grant naming `profile`.
fn authz(profile: Option<&'static str>) -> EgressAuthz {
    authz_with(Some(WorkspaceConfig {
        profile: profile.map(str::to_string),
        ..Default::default()
    }))
}

fn authz_with(grant: Option<WorkspaceConfig>) -> EgressAuthz {
    EgressAuthz::new(
        zones(),
        Arc::new(CachedPods::new(Arc::new(Pods))),
        Arc::new(Callers),
        Arc::new(Grants(grant)),
        None,
        None,
    )
}

/// A request on the `smoke` gateway's route chain for its own host.
fn request(source: &str, host: &str, path: &str) -> ZoneRequest {
    ZoneRequest {
        gateway: "smoke".into(),
        pass_through: false,
        route: Some(host_only(host).to_ascii_lowercase()),
        route_methods: None,
        outside: false,
        source: source.parse().unwrap(),
        host: host.into(),
        port: None,
        method: "GET".into(),
        path: path.into(),
        headers: Vec::new(),
        body: Vec::new(),
        body_complete: true,
    }
}

/// A request on the `smoke` gateway's relay listener, which names no route.
fn relay(source: &str, host: &str, path: &str) -> ZoneRequest {
    ZoneRequest {
        route: None,
        ..request(source, host, path)
    }
}

/// A `CONNECT` through the `shared` gateway.
fn connect(source: &str, authority: &str) -> ZoneRequest {
    ZoneRequest {
        gateway: "shared".into(),
        pass_through: true,
        route: None,
        route_methods: None,
        outside: false,
        source: source.parse().unwrap(),
        host: authority.into(),
        port: authority.rsplit_once(':').and_then(|(_, p)| p.parse().ok()),
        method: "CONNECT".into(),
        path: String::new(),
        headers: Vec::new(),
        body: Vec::new(),
        body_complete: true,
    }
}

/// A TLS `ClientHello` the `shared` gateway's 443 listener read.
fn sni(source: &str, server_name: &str) -> ZoneRequest {
    ZoneRequest {
        method: String::new(),
        host: server_name.into(),
        port: Some(443),
        ..connect(source, server_name)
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
async fn a_host_other_than_the_route_is_refused() {
    let mut crossed = request(SANDBOX_IP, "other.example.com", "/v1");
    crossed.route = Some("api.example.com".into());

    let (status, message) = denied(authz(Some("smoke")).check(&crossed).await);

    assert_eq!(status, 403);
    assert!(
        message.contains("server name is api.example.com, but its request names other.example.com"),
        "{message}"
    );
}

#[tokio::test]
async fn a_route_refuses_a_method_outside_its_methods() {
    let authz = authz(Some("smoke"));
    let mut read = request(SANDBOX_IP, "api.example.com", "/v1");
    read.route_methods = Some(vec!["GET".into(), "HEAD".into()]);
    assert!(allowed(authz.check(&read).await));

    let write = ZoneRequest {
        method: "PUT".into(),
        ..read
    };
    let (status, message) = denied(authz.check(&write).await);
    assert_eq!(status, 405);
    assert!(
        message.contains("api.example.com admits only GET, HEAD, not PUT"),
        "{message}"
    );
}

#[tokio::test]
async fn the_relay_reaches_only_its_service_routes() {
    let (_, message) = denied(
        authz(Some("smoke"))
            .check(&relay(SANDBOX_IP, "api.example.com", "/v1"))
            .await,
    );
    assert!(
        message.contains("does not reach api.example.com"),
        "{message}"
    );
}

#[tokio::test]
async fn an_unknown_ip_an_unzoned_pod_or_another_gateway_is_refused() {
    let authz = authz(Some("smoke"));
    let (_, message) = denied(
        authz
            .check(&request("10.0.9.9", "api.example.com", "/"))
            .await,
    );
    assert!(message.contains("No live sandbox pod"), "{message}");
    let (_, message) = denied(
        authz
            .check(&request("10.0.1.6", "api.example.com", "/"))
            .await,
    );
    assert!(message.contains("is no egress zone"), "{message}");
    let mut other_gateway = request(SANDBOX_IP, "api.example.com", "/");
    other_gateway.gateway = "shared".into();
    let (_, message) = denied(authz.check(&other_gateway).await);
    assert!(
        message.contains("served by the `smoke` gateway, not `shared`"),
        "{message}"
    );
}

#[tokio::test]
async fn a_grant_naming_no_profile_leaves_a_sealed_pod_refused() {
    let (_, message) = denied(
        authz(None)
            .check(&request(SANDBOX_IP, "api.example.com", "/"))
            .await,
    );
    assert!(
        message.contains("gives this Workspace the `smoke` profile"),
        "{message}"
    );
}

#[tokio::test]
async fn a_service_route_without_service_proxies_is_refused() {
    let (_, message) = denied(
        authz(Some("smoke"))
            .check(&relay(
                SANDBOX_IP,
                "smoke-gateway",
                "/proxy/grafana/api/health",
            ))
            .await,
    );
    assert!(message.contains("serves no service proxies"), "{message}");
}

/// `zoned`'s one rule names only the `smoke` zone, so another zone's request
/// matches no rule.
#[tokio::test]
async fn a_zoned_rule_admits_only_its_own_zones_relay() {
    use crate::service_proxy::test_support::{Seen, fake_upstream, gateway};

    let upstream = fake_upstream(Seen::default()).await;
    let services = Arc::new(gateway(&upstream, &[], &[("ZONED_TOKEN", "zoned-secret")]));
    let authz = |grant: WorkspaceConfig| {
        EgressAuthz::new(
            zones(),
            Arc::new(CachedPods::new(Arc::new(Pods))),
            Arc::new(Callers),
            Arc::new(Grants(Some(grant))),
            Some(Arc::clone(&services)),
            None,
        )
    };
    let smoke = authz(WorkspaceConfig {
        profile: Some("smoke".into()),
        ..Default::default()
    });
    let verdict = smoke
        .check(&relay(
            SANDBOX_IP,
            "smoke-gateway",
            "/proxy/zoned/api/health",
        ))
        .await;
    assert!(
        matches!(&verdict, Verdict::Allow { headers, .. }
            if headers.iter().any(|(k, v)| k == "authorization" && v.ends_with("zoned-secret"))),
        "{verdict:?}"
    );

    let user = authz(WorkspaceConfig::default());
    let mut through_user = relay(USER_IP, "shared-gateway", "/proxy/zoned/api/health");
    through_user.gateway = "shared".into();
    let (status, message) = denied(user.check(&through_user).await);
    assert_eq!(status, 403);
    assert!(message.contains("allows no GET /api/health"), "{message}");
}

#[tokio::test]
async fn a_service_route_with_an_incomplete_body_is_refused() {
    let mut partial = relay(SANDBOX_IP, "smoke-gateway", "/proxy/grafana/api/health");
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
async fn an_observing_zone_tunnels_outside_its_allowlist_but_still_needs_its_pod() {
    let authz = authz_with(None);
    for (authority, would_refuse) in [
        ("pypi.org:443", None),
        ("example.com:443", Some("host_not_allowed")),
        ("pypi.org:22", Some("port_not_allowed")),
    ] {
        let mut seen = Seen {
            zone: None,
            sandbox: None,
            observed: None,
        };
        assert!(
            authz
                .decide(&connect(AUDIT_IP, authority), &mut seen)
                .await
                .is_ok(),
            "{authority}"
        );
        assert_eq!(seen.observed, would_refuse, "{authority}");
    }
    let (status, _) = denied(authz.check(&connect("10.0.1.9", "pypi.org:443")).await);
    assert_eq!(status, 403);
    // A pod outside every shared zone, on the shared gateway.
    let (status, _) = denied(authz.check(&connect(SANDBOX_IP, "pypi.org:443")).await);
    assert_eq!(status, 403);
}

#[tokio::test]
async fn a_shared_zone_tunnels_to_the_workspace_bucket_and_no_other() {
    let authz =
        authz_with(None).with_storage_host(Some("workspaces.s3.eu-north-1.amazonaws.com".into()));
    assert!(allowed(
        authz
            .check(&connect(
                USER_IP,
                "workspaces.s3.eu-north-1.amazonaws.com:443"
            ))
            .await
    ));
    let (status, _) = denied(
        authz
            .check(&connect(USER_IP, "other.s3.eu-north-1.amazonaws.com:443"))
            .await,
    );
    assert_eq!(status, 403);
    // Path-style addressing would name any bucket.
    denied(
        authz
            .check(&connect(USER_IP, "s3.eu-north-1.amazonaws.com:443"))
            .await,
    );
}

#[tokio::test]
async fn a_grant_adds_egress_hosts_to_its_own_zone_only() {
    let grant = |profile: &str| {
        authz_with(Some(WorkspaceConfig {
            profile: Some(profile.into()),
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
async fn a_gateway_refuses_another_gateways_or_an_unzoned_pod() {
    let authz = authz(Some("smoke"));
    let (_, message) = denied(authz.check(&connect(SANDBOX_IP, "pypi.org:443")).await);
    assert!(
        message.contains("served by the `smoke` gateway"),
        "{message}"
    );
    let (_, message) = denied(authz.check(&connect("10.0.1.6", "pypi.org:443")).await);
    assert!(message.contains("is no egress zone"), "{message}");
}

#[tokio::test]
async fn a_sealed_profile_without_a_grant_is_refused_a_tunnel() {
    let mut tunnel = connect(SANDBOX_IP, "api.example.com:443");
    tunnel.gateway = "smoke".into();
    let (_, message) = denied(authz_with(None).check(&tunnel).await);
    assert!(
        message.contains("gives this Workspace the `smoke` profile"),
        "{message}"
    );
}

/// A role-default profile's gateway admits its pod without a grant, still
/// within the allowlist.
#[tokio::test]
async fn a_role_default_profile_needs_no_grant() {
    let mut pass_through = sni(USER_IP, "pypi.org");
    assert!(allowed(authz_with(None).check(&pass_through).await));

    pass_through.host = "example.com".into();
    let (_, message) = denied(authz_with(None).check(&pass_through).await);
    assert!(message.contains("example.com"), "{message}");
}

/// A pod started on a granted profile is refused once its grant is gone or
/// names another profile.
#[tokio::test]
async fn a_revoked_grant_on_a_non_default_profile_is_refused() {
    assert!(allowed(
        authz(Some("team"))
            .check(&connect(TEAM_IP, "pypi.org:443"))
            .await
    ));
    for revoked in [authz_with(None), authz(None), authz(Some("user"))] {
        let (status, message) = denied(revoked.check(&connect(TEAM_IP, "pypi.org:443")).await);
        assert_eq!(status, 403);
        assert!(
            message.contains("gives this Workspace the `team` profile"),
            "{message}"
        );
    }
}

/// A grant naming a profile takes the Workspace off its role default.
#[tokio::test]
async fn a_grant_naming_another_profile_refuses_the_role_default() {
    let (_, message) = denied(
        authz(Some("team"))
            .check(&connect(USER_IP, "pypi.org:443"))
            .await,
    );
    assert!(
        message.contains("gives this Workspace the `user` profile"),
        "{message}"
    );
}

#[test]
fn a_host_loses_its_port_but_not_an_ipv6_literal() {
    assert_eq!(host_only("api.example.com:443"), "api.example.com");
    assert_eq!(host_only("api.example.com"), "api.example.com");
    assert_eq!(host_only("[::1]:443"), "[::1]");
    assert_eq!(host_only("[::1]"), "[::1]");
    assert_eq!(host_only("api.example.com.:443"), "api.example.com");
    assert_eq!(host_only("api.example.com."), "api.example.com");
}

#[test]
fn a_credential_header_keeps_its_slot_and_the_rest_are_dropped() {
    let bearer = vec![("authorization".to_string(), "Bearer s".to_string())];
    assert_eq!(dropped(&bearer), ["cookie"]);
    let custom = vec![("X-Api-Key".to_string(), "s".to_string())];
    assert_eq!(dropped(&custom), ["authorization", "cookie"]);
}

// --- network secrets ---

use sandbox_proto::auth::network_secret_placeholder;

use super::super::network_secrets::NetworkSecrets;
use crate::secret_refs::SecretRefs;

const TOKEN_SECRET: &str = "task-token-secret";
/// In `TASK_TOKEN_PREVIOUS_SECRETS`: it verifies but no longer signs.
const PREVIOUS_TOKEN_SECRET: &str = "previous-task-token-secret";

/// The `smoke` zone's route secrets, mounted from [`mounted_route_secrets`]:
/// `LINEAR_API_KEY` on `api.example.com`, `GRAPHQL_KEY` on `POST /graphql`
/// there, and `DS_KEY` on a `/api/ds/query` over nonprod datasources.
fn authz_with_secrets() -> EgressAuthz {
    static MOUNTED: std::sync::LazyLock<tempfile::TempDir> =
        std::sync::LazyLock::new(mounted_route_secrets);
    authz_with_secret_dir(MOUNTED.path())
}

/// [`authz_with_secrets`] with the route secrets' Secrets mounted under `dir`.
fn authz_with_secret_dir(dir: &std::path::Path) -> EgressAuthz {
    EgressAuthz::new(
        zones(),
        Arc::new(CachedPods::new(Arc::new(Pods))),
        Arc::new(Callers),
        Arc::new(Grants(Some(WorkspaceConfig {
            profile: Some("smoke".into()),
            ..Default::default()
        }))),
        None,
        Some(Arc::new(NetworkSecrets::new(
            Some(moatless_core::token_keys::TokenKeys::new(
                TOKEN_SECRET,
                vec![PREVIOUS_TOKEN_SECRET.into()],
            )),
            SecretRefs::under(dir),
        ))),
    )
}

fn placeholder(sandbox: &str, key: &str) -> String {
    network_secret_placeholder(TOKEN_SECRET, sandbox, key)
}

fn with_bearer(host: &str, path: &str, bearer: &str) -> ZoneRequest {
    let mut request = request(SANDBOX_IP, host, path);
    request.headers = vec![
        (":authority".into(), host.into()),
        ("authorization".into(), format!("Bearer {bearer}")),
        ("accept".into(), "application/json".into()),
    ];
    request
}

#[tokio::test]
async fn a_bound_host_gets_the_value_in_the_header() {
    let authz = authz_with_secrets();
    let request = with_bearer(
        "api.example.com:443",
        "/graphql",
        &placeholder("task-1", "LINEAR_API_KEY"),
    );

    let expected = Verdict::Allow {
        headers: vec![("authorization".into(), "Bearer lin_api_real".into())],
        remove: vec![],
    };
    assert_eq!(authz.check(&request).await, expected);
}

#[tokio::test]
async fn a_placeholder_from_a_previous_token_key_is_still_swapped() {
    let authz = authz_with_secrets();
    let request = with_bearer(
        "api.example.com:443",
        "/graphql",
        &network_secret_placeholder(PREVIOUS_TOKEN_SECRET, "task-1", "LINEAR_API_KEY"),
    );

    assert_eq!(
        authz.check(&request).await,
        Verdict::Allow {
            headers: vec![("authorization".into(), "Bearer lin_api_real".into())],
            remove: vec![],
        }
    );
}

fn with_basic(host: &str, credentials: &str) -> ZoneRequest {
    use base64::Engine as _;
    let mut request = request(SANDBOX_IP, host, "/oauth2/token");
    request.headers = vec![(
        "authorization".into(),
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials)
        ),
    )];
    request
}

#[tokio::test]
async fn a_placeholder_password_in_basic_credentials_is_swapped() {
    let request = with_basic(
        "api.example.com",
        &format!("client-id:{}", placeholder("task-1", "LINEAR_API_KEY")),
    );

    let expected = Verdict::Allow {
        headers: vec![(
            "authorization".into(),
            "Basic Y2xpZW50LWlkOmxpbl9hcGlfcmVhbA==".into(),
        )],
        remove: vec![],
    };
    assert_eq!(authz_with_secrets().check(&request).await, expected);
}

#[tokio::test]
async fn unpadded_basic_credentials_are_swapped_too() {
    let mut request = with_basic(
        "api.example.com",
        &format!("id:{}", placeholder("task-1", "LINEAR_API_KEY")),
    );
    let (_, value) = &mut request.headers[0];
    let trimmed = value.trim_end_matches('=').to_string();
    assert_ne!(*value, trimmed, "the encoding must carry padding to strip");
    *value = trimmed;

    let Verdict::Allow { headers, .. } = authz_with_secrets().check(&request).await else {
        panic!("an unpadded Basic placeholder must be swapped");
    };
    assert_eq!(
        headers,
        [("authorization".into(), "Basic aWQ6bGluX2FwaV9yZWFs".into())]
    );
}

#[tokio::test]
async fn basic_credentials_without_a_placeholder_pass_unchanged() {
    let request = with_basic("other.example.com", "client-id:plain");

    assert_eq!(
        authz_with_secrets().check(&request).await,
        Verdict::Allow {
            headers: vec![],
            remove: vec![],
        }
    );
}

#[tokio::test]
async fn a_placeholder_in_basic_credentials_is_refused_on_an_unbound_host() {
    let request = with_basic(
        "other.example.com",
        &format!("id:{}", placeholder("task-1", "LINEAR_API_KEY")),
    );

    let (status, message) = denied(authz_with_secrets().check(&request).await);

    assert_eq!(status, 403);
    assert!(
        message.contains("not bound to other.example.com"),
        "{message}"
    );
}

#[tokio::test]
async fn without_network_secrets_a_basic_placeholder_is_refused() {
    let request = with_basic(
        "api.example.com",
        &format!("id:{}", placeholder("task-1", "LINEAR_API_KEY")),
    );

    let (status, _) = denied(authz(Some("smoke")).check(&request).await);

    assert_eq!(status, 403);
}

#[tokio::test]
async fn an_unbound_zone_host_is_refused() {
    let request = with_bearer(
        "other.example.com",
        "/",
        &placeholder("task-1", "LINEAR_API_KEY"),
    );

    let (status, message) = denied(authz_with_secrets().check(&request).await);

    assert_eq!(status, 403);
    assert!(
        message.contains("not bound to other.example.com"),
        "{message}"
    );
}

/// `LINEAR_API_KEY` is bound to `api.example.com`; the connection's SNI chose
/// `other.example.com`'s upstream.
#[tokio::test]
async fn a_secret_for_another_host_is_not_swapped_on_a_route() {
    let mut crossed = with_bearer(
        "api.example.com",
        "/graphql",
        &placeholder("task-1", "LINEAR_API_KEY"),
    );
    crossed.route = Some("other.example.com".into());

    let (status, message) = denied(authz_with_secrets().check(&crossed).await);

    assert_eq!(status, 403);
    assert!(
        message.contains("server name is other.example.com"),
        "{message}"
    );
}

#[tokio::test]
async fn a_placeholder_in_the_query_or_the_body_is_refused() {
    let p = placeholder("task-1", "LINEAR_API_KEY");
    let in_query = request(SANDBOX_IP, "api.example.com", &format!("/v1?key={p}"));
    let mut in_body = request(SANDBOX_IP, "api.example.com", "/v1");
    in_body.body = format!("{{\"key\":\"{p}\"}}").into_bytes();

    for request in [in_query, in_body] {
        let (status, message) = denied(authz_with_secrets().check(&request).await);
        assert_eq!(status, 400);
        assert!(message.contains("only in a request header"), "{message}");
    }
}

#[tokio::test]
async fn another_sandboxs_placeholder_or_an_unknown_key_is_refused() {
    for bearer in [
        placeholder("task-2", "LINEAR_API_KEY"),
        placeholder("task-1", "NOT_A_SECRET"),
        "msk_LINEAR_API_KEY_0123456789abcdef".to_string(),
    ] {
        let request = with_bearer("api.example.com", "/", &bearer);
        let (status, message) = denied(authz_with_secrets().check(&request).await);
        assert_eq!(status, 403, "{bearer}");
        assert!(
            message.contains("is not the placeholder of a route secret"),
            "{message}"
        );
    }
}

fn graphql(method: &str, path: &str) -> ZoneRequest {
    let mut request = with_bearer(
        "api.example.com",
        path,
        &placeholder("task-1", "GRAPHQL_KEY"),
    );
    request.method = method.into();
    request
}

#[tokio::test]
async fn a_secret_bound_to_a_method_and_path_is_swapped_there_only() {
    let allowed = authz_with_secrets()
        .check(&graphql("POST", "/graphql/v2?x=1"))
        .await;
    assert_eq!(
        allowed,
        Verdict::Allow {
            headers: vec![("authorization".into(), "Bearer gql_real".into())],
            remove: vec![],
        }
    );

    for (method, path, refused) in [
        ("GET", "/graphql", "not bound to GET /graphql"),
        ("POST", "/graphqlx", "not bound to POST /graphqlx"),
        ("POST", "/admin", "not bound to POST /admin"),
    ] {
        let authz = authz_with_secrets();
        let mut seen = Seen {
            zone: None,
            sandbox: None,
            observed: None,
        };
        let refusal = authz
            .decide(&graphql(method, path), &mut seen)
            .await
            .unwrap_err();
        assert_eq!(refusal.reason(), "network_secret_misuse", "{method} {path}");
        assert_eq!(refusal.secret_key(), Some("GRAPHQL_KEY"));
        assert_eq!(refusal.status(), 403);
        assert!(refusal.to_string().contains(refused), "{refusal}");
    }
}

#[tokio::test]
async fn an_ambiguous_path_is_refused_for_a_path_bound_secret() {
    for path in [
        "/graphql/../admin",
        "/graphql/%2e%2e/admin",
        "/graphql%2Fadmin",
        "/graphql\\admin",
    ] {
        let (status, message) = denied(authz_with_secrets().check(&graphql("POST", path)).await);
        assert_eq!(status, 400, "{path}");
        assert!(message.contains("encoded separator"), "{message}");
    }
    // A secret bound to no path does not judge the path.
    let request = with_bearer(
        "api.example.com",
        "/v1/../x",
        &placeholder("task-1", "LINEAR_API_KEY"),
    );
    let verdict = authz_with_secrets().check(&request).await;
    assert!(matches!(verdict, Verdict::Allow { .. }), "{verdict:?}");
}

fn ds_request(method: &str, path: &str, body: &str) -> ZoneRequest {
    let mut request = with_bearer("api.example.com", path, &placeholder("task-1", "DS_KEY"));
    request.method = method.into();
    request.body = body.as_bytes().to_vec();
    request
}

#[tokio::test]
async fn a_ds_query_over_only_allowed_datasources_gets_the_value() {
    let body = r#"{"queries":[{"refId":"A","datasource":{"uid":"prometheus"}},
                              {"refId":"B","datasource":{"uid":"loki"}}],"from":"now-1h"}"#;
    let verdict = authz_with_secrets()
        .check(&ds_request("POST", "/api/ds/query", body))
        .await;
    assert_eq!(
        verdict,
        Verdict::Allow {
            headers: vec![("authorization".into(), "Bearer ds_real".into())],
            remove: vec![],
        }
    );
}

#[tokio::test]
async fn a_ds_query_naming_one_other_datasource_or_none_is_refused() {
    for body in [
        r#"{"queries":[{"refId":"A","datasource":{"uid":"prometheus"}},
                       {"refId":"B","datasource":{"uid":"prometheus-prod"}}]}"#,
        r#"{"queries":[{"refId":"A","datasourceId":7}]}"#,
        r#"{"queries":[]}"#,
        r#"{"from":"now-1h"}"#,
        "not json",
    ] {
        let (status, message) = denied(
            authz_with_secrets()
                .check(&ds_request("POST", "/api/ds/query", body))
                .await,
        );
        assert_eq!(status, 403, "{body}");
        assert!(
            message.contains("not bound to POST /api/ds/query with this body"),
            "{body}: {message}"
        );
    }
}

#[tokio::test]
async fn a_ds_query_whose_body_the_gateway_cut_short_is_refused() {
    let mut request = ds_request(
        "POST",
        "/api/ds/query",
        r#"{"queries":[{"refId":"A","datasource":{"uid":"prometheus"}}]}"#,
    );
    request.body_complete = false;
    let (status, message) = denied(authz_with_secrets().check(&request).await);
    assert_eq!(status, 403);
    assert!(message.contains("with this body"), "{message}");
}

#[tokio::test]
async fn a_query_rule_binds_a_secret_to_one_parameter_value() {
    let allowed = authz_with_secrets()
        .check(&ds_request("GET", "/api/search?type=dash-db", ""))
        .await;
    assert!(matches!(allowed, Verdict::Allow { .. }), "{allowed:?}");
    for query in ["?type=dash-folder", "", "?type=dash-db&type=x"] {
        let path = format!("/api/search{query}");
        let (status, message) = denied(
            authz_with_secrets()
                .check(&ds_request("GET", &path, ""))
                .await,
        );
        assert_eq!(status, 403, "{query}");
        assert!(message.contains("with this query"), "{query}: {message}");
    }
}

#[tokio::test]
async fn a_placeholder_is_never_swapped_on_trace_or_options() {
    for method in ["TRACE", "OPTIONS"] {
        let mut request = with_bearer(
            "api.example.com",
            "/",
            &placeholder("task-1", "LINEAR_API_KEY"),
        );
        request.method = method.into();
        let (status, message) = denied(authz_with_secrets().check(&request).await);
        assert_eq!(status, 403, "{method}");
        assert!(
            message.contains(&format!("not bound to {method}")),
            "{message}"
        );
    }
}

#[tokio::test]
async fn a_placeholder_on_a_service_route_is_refused_as_misuse() {
    let mut request = relay(SANDBOX_IP, "smoke-gateway", "/proxy/grafana/api/health");
    request.headers = vec![("x-api-key".into(), placeholder("task-1", "LINEAR_API_KEY"))];
    let authz = authz_with_secrets();
    let mut seen = Seen {
        zone: None,
        sandbox: None,
        observed: None,
    };

    let refusal = authz.decide(&request, &mut seen).await.unwrap_err();

    assert_eq!(refusal.reason(), "network_secret_misuse");
    assert_eq!(refusal.status(), 403);
}

#[tokio::test]
async fn without_network_secrets_a_placeholder_is_refused() {
    let request = with_bearer(
        "api.example.com",
        "/",
        &placeholder("task-1", "LINEAR_API_KEY"),
    );

    let (status, _) = denied(authz(Some("smoke")).check(&request).await);

    assert_eq!(status, 403);
}

#[tokio::test]
async fn a_zone_that_allows_any_host_tunnels_anywhere_on_its_ports_only() {
    let authz = authz(Some("open"));
    for request in [
        connect(OPEN_IP, "example.com:443"),
        sni(OPEN_IP, "anything.example.org"),
    ] {
        let mut seen = Seen {
            zone: None,
            sandbox: None,
            observed: None,
        };
        assert!(
            authz.decide(&request, &mut seen).await.is_ok(),
            "{}",
            request.host
        );
        assert_eq!(seen.observed, None, "{}", request.host);
    }
    let (_, message) = denied(authz.check(&connect(OPEN_IP, "example.com:22")).await);
    assert!(message.contains("port 22"), "{message}");
}

/// Any host, but not around a route's chain, nor onto the load balancer.
#[tokio::test]
async fn a_zone_that_allows_any_host_keeps_its_route_and_load_balancer_refusals() {
    let authz = with_ingress(authz(Some("open"))).await;
    for request in [
        connect(OPEN_IP, "registry.example.com:443"),
        connect(OPEN_IP, "x.preview.example.com:443"),
        sni(OPEN_IP, "x.preview.example.com"),
    ] {
        denied(authz.check(&request).await);
    }
    assert!(allowed(
        authz.check(&connect(OPEN_IP, "example.com:443")).await
    ));
}

/// Its pod still needs the profile: allowing any host grants no Workspace.
#[tokio::test]
async fn a_zone_that_allows_any_host_still_refuses_an_ungranted_pod() {
    let (status, message) = denied(
        authz_with(None)
            .check(&connect(OPEN_IP, "example.com:443"))
            .await,
    );
    assert_eq!(status, 403);
    assert!(message.contains("`open` profile"), "{message}");
}

#[tokio::test]
async fn a_shared_zone_judges_a_server_name_as_it_judges_a_tunnel() {
    let authz =
        authz_with(None).with_storage_host(Some("workspaces.s3.eu-north-1.amazonaws.com".into()));
    assert!(allowed(authz.check(&sni(USER_IP, "pypi.org")).await));
    assert!(allowed(
        authz
            .check(&sni(USER_IP, "workspaces.s3.eu-north-1.amazonaws.com"))
            .await
    ));
    let (status, message) = denied(authz.check(&sni(USER_IP, "example.com")).await);
    assert_eq!(status, 403);
    assert!(message.contains("does not reach example.com"), "{message}");
}

/// The shutdown flush runs after `deletionTimestamp` is set, and goes to the
/// bucket; anything else from a terminating pod may be another pod's.
#[tokio::test]
async fn a_terminating_pod_reaches_only_the_workspace_bucket() {
    let bucket = "workspaces.s3.eu-north-1.amazonaws.com";
    let authz = authz_with(None).with_storage_host(Some(bucket.into()));
    assert!(allowed(
        authz
            .check(&connect(TERMINATING_IP, &format!("{bucket}:443")))
            .await
    ));
    assert!(allowed(authz.check(&sni(TERMINATING_IP, bucket)).await));

    assert!(allowed(
        authz.check(&connect(USER_IP, "pypi.org:443")).await
    ));
    let (status, message) = denied(authz.check(&connect(TERMINATING_IP, "pypi.org:443")).await);
    assert_eq!(status, 403);
    assert!(message.contains("terminating"), "{message}");
    denied(authz.check(&sni(TERMINATING_IP, "pypi.org")).await);
}

/// A route's `methods` would not hold on a tunnel or a pass-through to its host.
#[tokio::test]
async fn a_route_host_is_refused_a_tunnel_even_by_an_observing_zone() {
    let authz = authz_with(None);
    for request in [
        connect(AUDIT_IP, "registry.example.com:443"),
        sni(AUDIT_IP, "registry.example.com"),
    ] {
        let mut seen = Seen {
            zone: None,
            sandbox: None,
            observed: None,
        };
        let refusal = authz.decide(&request, &mut seen).await.unwrap_err();
        assert_eq!(refusal.reason(), "route_host_forwarded", "{}", request.host);
    }
}

#[tokio::test]
async fn a_nameless_request_is_refused_even_by_an_observing_zone() {
    let authz = authz_with(None);
    for source in [USER_IP, AUDIT_IP] {
        let mut seen = Seen {
            zone: None,
            sandbox: None,
            observed: None,
        };
        let refusal = authz.decide(&sni(source, ""), &mut seen).await.unwrap_err();
        assert_eq!(refusal.reason(), "no_host_name", "{source}");
    }
}

#[tokio::test]
async fn plain_http_through_the_shared_gateway_needs_its_port_allowed() {
    let mut plain = connect(USER_IP, "pypi.org");
    plain.method = "GET".into();
    plain.port = Some(80);
    let (_, message) = denied(authz_with(None).check(&plain).await);
    assert!(message.contains("port 80"), "{message}");
}

#[tokio::test]
async fn a_route_host_with_a_root_dot_is_refused_a_tunnel_even_by_an_observing_zone() {
    let authz = authz_with(None);
    let mut seen = Seen {
        zone: None,
        sandbox: None,
        observed: None,
    };
    let outcome = authz
        .decide(&sni(AUDIT_IP, "registry.example.com."), &mut seen)
        .await;
    assert!(matches!(outcome, Err(Refusal::RouteHostForwarded { .. })));
}

#[tokio::test]
async fn a_placeholder_outside_a_credential_header_is_refused() {
    let authz = authz_with_secrets();
    for name in ["user-agent", "x-forwarded-for", "x-request-id", "x-debug"] {
        let mut request = with_bearer("api.example.com:443", "/graphql", "no-placeholder");
        request
            .headers
            .push((name.into(), placeholder("task-1", "LINEAR_API_KEY")));
        assert_eq!(denied(authz.check(&request).await).0, 400, "{name}");
    }
}

#[tokio::test]
async fn a_placeholder_in_an_api_key_header_is_swapped() {
    let authz = authz_with_secrets();
    let mut request = request(SANDBOX_IP, "api.example.com:443", "/");
    request.headers = vec![("x-api-key".into(), placeholder("task-1", "LINEAR_API_KEY"))];
    assert_eq!(
        authz.check(&request).await,
        Verdict::Allow {
            headers: vec![("x-api-key".into(), "lin_api_real".into())],
            remove: vec![],
        }
    );
}

/// A read on the `smoke` route `other.example.com`, whose route secret has no
/// rules, marked outside the team, carrying `name: value`.
fn outside(name: &str, value: &str) -> ZoneRequest {
    outside_on("other.example.com:443", name, value)
}

/// [`outside`] on the route `host`.
fn outside_on(host: &str, name: &str, value: &str) -> ZoneRequest {
    let mut request = request(SANDBOX_IP, host, "/pkg/a.tgz");
    request.outside = true;
    request.headers = vec![(name.into(), value.into())];
    request
}

fn removed(verdict: Verdict) -> Vec<String> {
    match verdict {
        Verdict::Allow { remove, .. } => remove,
        Verdict::Deny { message, .. } => panic!("refused: {message}"),
    }
}

/// An injected token could push, publish or call a model as its attacker.
#[tokio::test]
async fn an_outside_route_drops_each_credential_header_the_pod_sent() {
    let authz = authz_with_secrets();
    for (name, value) in [
        ("authorization", "Bearer ghp_attacker"),
        ("proxy-authorization", "Basic YTpi"),
        ("cookie", "session=attacker"),
        ("x-api-key", "sk-ant-attacker"),
        ("private-token", "glpat-attacker"),
    ] {
        let remove = removed(authz.check(&outside(name, value)).await);
        assert!(remove.iter().any(|r| r == name), "{name}: {remove:?}");
    }
}

#[tokio::test]
async fn an_outside_route_keeps_a_placeholder_bound_to_its_host() {
    let authz = authz_with_secrets();
    let request = outside_on(
        "api.example.com:443",
        "authorization",
        &format!("Bearer {}", placeholder("task-1", "LINEAR_API_KEY")),
    );
    let Verdict::Allow { headers, remove } = authz.check(&request).await else {
        panic!("refused");
    };
    assert_eq!(
        headers,
        [(
            "authorization".to_string(),
            "Bearer lin_api_real".to_string()
        )]
    );
    assert!(!remove.iter().any(|r| r == "authorization"), "{remove:?}");
    assert!(remove.iter().any(|r| r == "cookie"), "{remove:?}");
}

#[tokio::test]
async fn an_outside_route_strips_a_caller_credential_to_a_rule_bound_host() {
    let request = outside_on("api.example.com:443", "authorization", "Bearer own");
    let remove = removed(authz_with_secrets().check(&request).await);
    assert!(remove.iter().any(|r| r == "authorization"), "{remove:?}");
}

#[tokio::test]
async fn a_route_inside_the_team_drops_nothing() {
    let mut request = outside("authorization", "Bearer token");
    request.outside = false;
    assert!(removed(authz_with_secrets().check(&request).await).is_empty());
}

#[tokio::test]
async fn an_outside_route_admits_only_short_plain_reads() {
    let authz = authz_with_secrets();
    let head = ZoneRequest {
        method: "HEAD".into(),
        ..outside("accept", "*/*")
    };
    assert!(matches!(authz.check(&head).await, Verdict::Allow { .. }));
    for (request, status, reason) in [
        (
            ZoneRequest {
                method: "PUT".into(),
                ..outside("accept", "*/*")
            },
            405,
            "GET and HEAD",
        ),
        (outside("upgrade", "websocket"), 403, "upgrade"),
        (outside("connection", "keep-alive, Upgrade"), 403, "upgrade"),
        (
            ZoneRequest {
                path: format!("/{}", "a".repeat(4096)),
                ..outside("accept", "*/*")
            },
            414,
            "4096",
        ),
        (
            ZoneRequest {
                host: "user:pass@api.example.com".into(),
                ..outside("accept", "*/*")
            },
            403,
            "user:pass@api.example.com",
        ),
    ] {
        let (got, message) = denied(authz.check(&request).await);
        assert_eq!(got, status, "{message}");
        assert!(message.contains(reason), "{message}");
    }
}

/// `alb`, the load balancer's name, and every name under `preview.example.com`
/// resolve to the load balancer; `api.example.com` does too, behind its route.
struct LoadBalancerDns;

#[async_trait]
impl super::super::own_address::Resolve for LoadBalancerDns {
    async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        let ingress =
            host == "alb" || host == "api.example.com" || host.ends_with(".preview.example.com");
        Ok(vec![
            if ingress {
                "203.0.113.10"
            } else {
                "198.51.100.7"
            }
            .parse()
            .unwrap(),
        ])
    }
}

async fn with_ingress(authz: EgressAuthz) -> EgressAuthz {
    let ingress = Arc::new(IngressAddresses::new(
        vec!["alb".into()],
        Arc::new(LoadBalancerDns),
    ));
    ingress.refresh().await;
    authz.with_ingress(ingress)
}

/// A forged `Host` through any name on the load balancer reaches the API, so
/// the refusal is by address and holds even while the zone observes.
#[tokio::test]
async fn a_tunnel_to_a_name_on_the_load_balancer_is_refused() {
    let authz = with_ingress(authz_with(None)).await;
    for request in [
        connect(AUDIT_IP, "x.preview.example.com:443"),
        sni(AUDIT_IP, "x.preview.example.com"),
        connect(AUDIT_IP, "203.0.113.10:443"),
    ] {
        let (status, message) = denied(authz.check(&request).await);
        assert_eq!(status, 403, "{}", request.host);
        assert!(message.contains("203.0.113.10"), "{message}");
    }
    assert!(allowed(
        authz.check(&connect(AUDIT_IP, "pypi.org:443")).await
    ));
}

#[tokio::test]
async fn a_route_reaches_the_load_balancer_because_the_gateway_sets_its_host() {
    let authz = with_ingress(authz(Some("smoke"))).await;
    assert!(allowed(
        authz
            .check(&request(SANDBOX_IP, "api.example.com", "/"))
            .await
    ));
}

/// The Secret `net` mounted under a temporary directory, holding the values of
/// the `smoke` zone's route secrets.
fn mounted_route_secrets() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let net = dir.path().join("net");
    std::fs::create_dir(&net).unwrap();
    std::fs::write(net.join("LIVE"), "lk_live_real\n").unwrap();
    std::fs::write(net.join("TEST"), "lk_test_real").unwrap();
    std::fs::write(net.join("LINEAR"), "lin_api_real").unwrap();
    std::fs::write(net.join("GRAPHQL"), "gql_real").unwrap();
    std::fs::write(net.join("DS"), "ds_real").unwrap();
    std::fs::write(net.join("OTHER"), "other_real").unwrap();
    dir
}

#[tokio::test]
async fn a_route_secret_is_swapped_on_its_route_from_the_mounted_secret() {
    let dir = mounted_route_secrets();
    let authz = authz_with_secret_dir(dir.path());
    let request = with_bearer(
        "api.example.com:443",
        "/v1/whoami",
        &placeholder("task-1", "EDSO_LIVE_API_KEY"),
    );

    assert_eq!(
        authz.check(&request).await,
        Verdict::Allow {
            headers: vec![("authorization".into(), "Bearer lk_live_real".into())],
            remove: vec![],
        }
    );
}

#[tokio::test]
async fn two_route_secrets_on_one_host_are_each_swapped_by_their_own_placeholder() {
    let dir = mounted_route_secrets();
    let authz = authz_with_secret_dir(dir.path());
    let request = with_bearer(
        "api.example.com",
        "/v1/whoami",
        &placeholder("task-1", "EDSO_TEST_API_KEY"),
    );

    assert_eq!(
        authz.check(&request).await,
        Verdict::Allow {
            headers: vec![("authorization".into(), "Bearer lk_test_real".into())],
            remove: vec![],
        }
    );
}

/// A key no route of the zone declares, such as a network secret stored
/// before route secrets, is refused rather than swapped from the database.
#[tokio::test]
async fn a_placeholder_for_a_key_the_zone_does_not_route_is_refused() {
    let request = with_bearer("api.example.com", "/", &placeholder("task-1", "MY_OWN_KEY"));

    let (status, message) = denied(authz_with_secrets().check(&request).await);

    assert_eq!(status, 403);
    assert!(
        message.contains("MY_OWN_KEY") && message.contains("is not the placeholder"),
        "{message}"
    );
}

#[tokio::test]
async fn a_route_secret_is_refused_off_its_route_and_outside_its_methods() {
    let dir = mounted_route_secrets();
    let authz = authz_with_secret_dir(dir.path());
    let other_host = with_bearer(
        "other.example.com",
        "/",
        &placeholder("task-1", "EDSO_LIVE_API_KEY"),
    );
    let mut post = with_bearer(
        "api.example.com",
        "/",
        &placeholder("task-1", "EDSO_TEST_API_KEY"),
    );
    post.method = "POST".into();

    for (request, target) in [(other_host, "other.example.com"), (post, "POST /")] {
        let (status, message) = denied(authz.check(&request).await);
        assert_eq!(status, 403, "{message}");
        assert!(
            message.contains(&format!("not bound to {target}")),
            "{message}"
        );
    }
}

/// `request` with `headers` added, as a sandbox sends them.
fn with_headers(mut request: ZoneRequest, headers: &[(&str, &str)]) -> ZoneRequest {
    request.headers.extend(
        headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
    );
    request
}

#[tokio::test]
async fn a_caller_credential_is_refused_on_a_host_whose_route_secret_has_rules() {
    let swapped = format!("Bearer {}", placeholder("task-1", "EDSO_TEST_API_KEY"));
    for headers in [
        vec![("authorization", "Bearer glsa_callers_own")],
        vec![("x-api-key", "callers_own")],
        vec![("authorization", "Basic dXNlcjpwYXNz")],
        vec![
            ("authorization", swapped.as_str()),
            ("x-api-key", "callers_own"),
        ],
    ] {
        let request = with_headers(request(SANDBOX_IP, "api.example.com", "/v1"), &headers);
        let mut seen = Seen {
            zone: None,
            sandbox: None,
            observed: None,
        };
        let refusal = authz_with_secrets()
            .decide(&request, &mut seen)
            .await
            .unwrap_err();
        assert_eq!(refusal.reason(), "caller_credential", "{headers:?}");
        assert_eq!(refusal.status(), 403, "{headers:?}");
        assert!(refusal.to_string().contains("api.example.com"), "{refusal}");
    }
}

#[tokio::test]
async fn a_caller_credential_passes_where_no_route_secret_has_rules_and_none_is_sent_bare() {
    let authz = authz_with_secrets();
    let own = with_headers(
        request(SANDBOX_IP, "other.example.com", "/v1"),
        &[("authorization", "Bearer callers_own")],
    );
    assert_eq!(
        authz.check(&own).await,
        Verdict::Allow {
            headers: vec![],
            remove: vec![],
        }
    );
    let bare = with_headers(
        request(SANDBOX_IP, "api.example.com", "/v1"),
        &[("accept", "application/json")],
    );
    assert_eq!(
        authz.check(&bare).await,
        Verdict::Allow {
            headers: vec![],
            remove: vec![],
        }
    );
}

#[tokio::test]
async fn an_unreadable_route_secret_refuses_rather_than_sending_the_placeholder() {
    let request = with_bearer(
        "api.example.com",
        "/",
        &placeholder("task-1", "EDSO_LIVE_API_KEY"),
    );

    let verdict = authz_with_secret_dir(std::path::Path::new("/nonexistent"))
        .check(&request)
        .await;

    assert!(!allowed(verdict));
}
