//! What a per-repo service account, network profile or egress opt-in changes on
//! the pod.

use super::fixtures::*;
use super::*;

/// Per-repo `sandboxServiceAccount` overrides the global default SA, and falls
/// back to the global default (here `None`) when unset.
#[test]
fn per_repo_sandbox_service_account_overrides_global() {
    // Unset on the repo → falls back to the global default (None in test_config).
    let config = test_config();
    let plan = test_plan();
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert_eq!(
        pod.spec.as_ref().unwrap().service_account_name,
        None,
        "unset per-repo SA falls back to the global default"
    );

    // Set on the repo → wins even when a global default is configured.
    let mut config = test_config();
    config.sandbox.service_account_name = Some("global-default-sa".to_string());
    let mut plan = test_plan();
    plan.repo_config.sandbox_service_account = Some("moatless-dev".to_string());
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert_eq!(
        pod.spec.as_ref().unwrap().service_account_name.as_deref(),
        Some("moatless-dev"),
        "per-repo SA overrides the global default"
    );
}

/// A repo with no `sandboxServiceAccount` refuses the `ServiceAccount` token
/// outright, and one that opted in leaves the field unset so that its own SA
/// decides — a global default SA alone earns no token either way.
#[test]
fn a_repo_that_did_not_opt_in_mounts_no_service_account_token() {
    let automounts = |config: &_, plan: &_| {
        build_pod(config, "task-1", plan, None, None)
            .unwrap()
            .spec
            .unwrap()
            .automount_service_account_token
    };

    let mut config = test_config();
    config.sandbox.service_account_name = Some("global-default-sa".to_string());
    assert_eq!(
        automounts(&config, &test_plan()),
        Some(false),
        "the global default SA carries no token"
    );

    let mut plan = test_plan();
    plan.repo_config.sandbox_service_account = Some("moatless-cluster-reader".to_string());
    assert_eq!(
        automounts(&config, &plan),
        None,
        "an opted-in repo defers to its ServiceAccount rather than forcing the token on"
    );
}

/// Per-repo `networkProfile` adds the `moatless.io/network-profile` pod label
/// (which a static `NetworkPolicy` selects); unset/blank adds no label.
#[test]
fn per_repo_network_profile_sets_pod_label() {
    const KEY: &str = "moatless.io/network-profile";

    let config = test_config();
    let plan = test_plan();
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert!(
        !pod.metadata.labels.as_ref().unwrap().contains_key(KEY),
        "unset network_profile adds no label"
    );

    let mut plan = test_plan();
    plan.repo_config.network_profile = Some("sealed-egress".to_string());
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert_eq!(
        pod.metadata
            .labels
            .as_ref()
            .unwrap()
            .get(KEY)
            .map(String::as_str),
        Some("sealed-egress"),
        "network_profile sets the pod label a NetworkPolicy can select"
    );

    // Blank/whitespace → treated as unset (no label, avoids invalid label value).
    let mut plan = test_plan();
    plan.repo_config.network_profile = Some("   ".to_string());
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert!(
        !pod.metadata.labels.as_ref().unwrap().contains_key(KEY),
        "blank network_profile adds no label"
    );
}

/// The egress proxy env is injected only when a URL is configured AND the pod's
/// network profile is in the opt-in list.
#[test]
fn egress_proxy_env_injected_only_for_opted_in_profile() {
    const URL: &str = "http://moatless-egress-proxy.moatless.svc.cluster.local:3128";

    let sandbox_proxy = |pod: &Pod, key: &str| -> Option<String> {
        pod.spec
            .as_ref()
            .unwrap()
            .containers
            .iter()
            .find(|c| c.name == "sandbox")
            .unwrap()
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.name == key)
            .and_then(|e| e.value.clone())
    };

    // Proxy configured + profile opted in → HTTPS_PROXY + NO_PROXY set.
    let mut config = test_config();
    config.sandbox.egress_proxy_url = Some(URL.to_string());
    config.sandbox.egress_proxy_profiles = vec!["sealed-egress".to_string()];
    config.sandbox.egress_proxy_no_proxy = "localhost,.svc.cluster.local".to_string();
    let mut plan = test_plan();
    plan.repo_config.network_profile = Some("sealed-egress".to_string());
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert_eq!(sandbox_proxy(&pod, "HTTPS_PROXY").as_deref(), Some(URL));
    assert_eq!(sandbox_proxy(&pod, "http_proxy").as_deref(), Some(URL));
    assert_eq!(
        sandbox_proxy(&pod, "NO_PROXY").as_deref(),
        Some("localhost,.svc.cluster.local")
    );

    // Profile NOT in the opt-in list → no proxy env, even with a URL set.
    let mut plan = test_plan();
    plan.repo_config.network_profile = Some("some-other-profile".to_string());
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert!(sandbox_proxy(&pod, "HTTPS_PROXY").is_none());

    // No proxy URL configured (default) → no proxy env, even when opted in.
    let config = test_config();
    let mut plan = test_plan();
    plan.repo_config.network_profile = Some("sealed-egress".to_string());
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert!(sandbox_proxy(&pod, "HTTPS_PROXY").is_none());
}

/// Once the deployment lists permitted service accounts, a plan naming any
/// other one fails to build, the deployment's default SA included: naming it
/// mounts its token.
#[test]
fn service_account_outside_the_allowlist_refuses_the_pod() {
    let mut config = test_config();
    config.sandbox.service_account_name = Some("moatless-sandbox".to_string());
    config.sandbox.allowed_service_accounts = vec!["moatless-cluster-reader".to_string()];

    let mut plan = test_plan();
    plan.repo_config.sandbox_service_account = Some("moatless-backend".to_string());
    let err = build_pod(&config, "task-1", &plan, None, None).unwrap_err();
    assert!(err.contains("moatless-backend"), "{err}");

    plan.repo_config.sandbox_service_account = Some("moatless-sandbox".to_string());
    assert!(build_pod(&config, "task-1", &plan, None, None).is_err());

    plan.repo_config.sandbox_service_account = Some("moatless-cluster-reader".to_string());
    assert!(build_pod(&config, "task-1", &plan, None, None).is_ok());

    config.sandbox.allowed_service_accounts.clear();
    plan.repo_config.sandbox_service_account = Some("moatless-backend".to_string());
    assert!(
        build_pod(&config, "task-1", &plan, None, None).is_ok(),
        "an empty allowlist restricts nothing"
    );
}

fn zone_config(privileged: bool, proxy_url: Option<&str>) -> Config {
    let proxy = proxy_url.map_or_default(|url| format!(r#","proxyUrl":"{url}""#));
    let mut config = test_config();
    config.sandbox.egress_proxy_url = Some("http://squid:3128".to_string());
    config.sandbox.egress_proxy_profiles = vec!["smoke".to_string()];
    let zones = format!(
        r#"{{"smoke":{{"gatewayHost":"smoke-gateway.moatless-gateways.svc.cluster.local",
            "clusterIp":"172.20.200.10","relayUpstream":"http://smoke-gateway.moatless-gateways.svc.cluster.local:8080",
            "hostAliases":["api.example.com"],"caConfigMap":"zone-ca","env":{{"AWS_REGION":"eu-north-1"}},
            "privileged":{privileged}{proxy}}}}}"#
    );
    config.sandbox.egress_zones =
        moatless_core::egress_zones::EgressZones::from_env(|key| match key {
            "SANDBOX_EGRESS_ZONES" => Some(zones.clone()),
            "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".to_string()),
            "KUBERNETES_SERVICE_HOST" => Some("172.20.0.1".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("t".to_string()),
            _ => None,
        })
        .unwrap();
    config
}

fn smoke_plan() -> ProvisionPlan {
    let mut plan = test_plan();
    plan.repo_config.network_profile = Some("smoke".to_string());
    plan
}

/// A zone pod reaches the gateway and the backend through `/etc/hosts`, and
/// trusts the zone CA through a bundle the init container builds.
#[test]
fn a_zone_pod_aliases_its_hosts_and_trusts_the_zone_ca() {
    let config = zone_config(false, None);
    let pod = build_pod(&config, "task-1", &smoke_plan(), None, None).unwrap();
    let labels = pod.metadata.labels.as_ref().unwrap();
    assert_eq!(labels["moatless.io/egress-zone"], "smoke");
    let spec = pod.spec.as_ref().unwrap();

    let aliases = spec.host_aliases.as_ref().unwrap();
    assert_eq!(aliases[0].ip, "172.20.200.10");
    assert_eq!(
        aliases[0].hostnames.as_deref().unwrap(),
        [
            "smoke-gateway.moatless-gateways.svc.cluster.local",
            "api.example.com"
        ]
    );
    assert_eq!(aliases[1].ip, "172.20.0.20");
    assert_eq!(
        aliases[1].hostnames.as_deref().unwrap(),
        ["moatless-backend.test.svc.cluster.local"]
    );
    assert_eq!(aliases[2].ip, "172.20.0.1");
    assert!(
        aliases[2]
            .hostnames
            .as_deref()
            .unwrap()
            .contains(&"kubernetes.default.svc".to_string())
    );

    let env = sandbox_env(&pod);
    let value = |key: &str| {
        env.iter()
            .find(|e| e.name == key)
            .and_then(|e| e.value.clone())
    };
    assert_eq!(
        value("SSL_CERT_FILE").as_deref(),
        Some("/etc/moatless/zone-trust/ca-bundle.crt")
    );
    assert_eq!(
        value("AWS_CA_BUNDLE").as_deref(),
        Some("/etc/moatless/zone-trust/ca-bundle.crt")
    );
    assert_eq!(value("AWS_REGION").as_deref(), Some("eu-north-1"));
    assert_eq!(
        value("NODE_EXTRA_CA_CERTS").as_deref(),
        Some("/etc/moatless/zone-ca/ca.crt")
    );
    assert_eq!(
        value("SERVICE_RELAY_UPSTREAM").as_deref(),
        Some("http://smoke-gateway.moatless-gateways.svc.cluster.local:8080")
    );
    assert!(
        value("HTTPS_PROXY").is_none(),
        "a zone without proxyUrl takes no Squid proxy either"
    );

    // No proxyUrl here, so the trust store flags are the whole value.
    assert_eq!(
        value("JAVA_TOOL_OPTIONS").as_deref(),
        Some(
            "-Djavax.net.ssl.trustStore=/etc/moatless/zone-trust/java-cacerts \
             -Djavax.net.ssl.trustStorePassword=changeit"
        )
    );

    let init = spec.init_containers.as_ref().unwrap();
    let prepare = init
        .iter()
        .find(|c| c.name == "prepare-zone-trust")
        .unwrap();
    let command = prepare.command.as_deref().unwrap();
    assert!(command[2].contains("keytool"), "{command:?}");
    assert!(command[2].contains("chmod u+w"), "{command:?}");
    assert_eq!(command[7..], ["java-cacerts", "changeit"]);
    let volumes = spec.volumes.as_ref().unwrap();
    let ca = volumes.iter().find(|v| v.name == "zone-ca").unwrap();
    assert_eq!(ca.config_map.as_ref().unwrap().name, "zone-ca");
}

/// A zone's forward proxy keeps the hosts the gateway terminates off `CONNECT`.
#[test]
fn a_zone_proxy_skips_the_aliased_hosts() {
    let config = zone_config(
        false,
        Some("http://smoke-gateway.moatless-gateways.svc.cluster.local:3128"),
    );
    let pod = build_pod(&config, "task-1", &smoke_plan(), None, None).unwrap();
    let env = sandbox_env(&pod);
    let value = |key: &str| {
        env.iter()
            .find(|e| e.name == key)
            .and_then(|e| e.value.clone())
    };
    assert_eq!(
        value("HTTPS_PROXY").as_deref(),
        Some("http://smoke-gateway.moatless-gateways.svc.cluster.local:3128")
    );
    assert_eq!(
        value("NO_PROXY"),
        Some(format!(
            "{},api.example.com",
            moatless_core::egress_zones::DEFAULT_NO_PROXY
        ))
    );
}

/// Only a privileged zone withholds the deployment-wide sandbox env.
#[test]
fn a_privileged_zone_withholds_the_deployment_env() {
    let has_sccache = |privileged: bool| {
        let mut config = zone_config(privileged, None);
        config.sandbox.extra_env = vec![("SCCACHE_S3_BUCKET".to_string(), "b".to_string())];
        let pod = build_pod(&config, "task-1", &smoke_plan(), None, None).unwrap();
        sandbox_env(&pod)
            .iter()
            .any(|e| e.name == "SCCACHE_S3_BUCKET")
    };
    assert!(!has_sccache(true));
    assert!(has_sccache(false));
}

fn shared_zone_config() -> Config {
    shared_zone_config_with(r#""dns":true"#)
}

/// A `user` zone on the shared gateway, its DNS setting given as `dns`.
fn shared_zone_config_with(dns: &str) -> Config {
    let mut config = test_config();
    let zones = format!(
        r#"{{"user":{{"gatewayHost":"zone-gateway.moatless-gateways.svc.cluster.local",
        "clusterIp":"172.20.0.51","sharedGateway":true,{dns},
        "proxyUrl":"http://zone-gateway.moatless-gateways.svc.cluster.local:3128",
        "noProxy":"localhost,.svc.cluster.local,10.0.0.0/8","allowedHosts":["pypi.org"]}}}}"#
    );
    config.sandbox.egress_zones =
        moatless_core::egress_zones::EgressZones::from_env(|key| match key {
            "SANDBOX_EGRESS_ZONES" => Some(zones.clone()),
            "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("t".to_string()),
            _ => None,
        })
        .unwrap();
    config
}

/// A steered zone's pod resolves through the gateway's resolver alone; a
/// `dns` zone keeps the cluster's.
#[test]
fn a_steered_zone_pod_resolves_through_the_gateway() {
    let dns = |zone_dns: &str| {
        let pod = build_pod(
            &shared_zone_config_with(zone_dns),
            "task-1",
            &user_plan(),
            None,
            None,
        )
        .unwrap();
        let spec = pod.spec.unwrap();
        (spec.dns_policy, spec.dns_config)
    };
    let (policy, config) = dns(r#""steerDns":true"#);
    assert_eq!(policy.as_deref(), Some("None"));
    let config = config.unwrap();
    assert_eq!(config.nameservers, Some(vec!["172.20.0.51".to_string()]));
    assert_eq!(
        config.searches.unwrap()[1..],
        ["svc.cluster.local", "cluster.local"]
    );
    assert_eq!(dns(r#""dns":true"#), (None, None));
}

fn user_plan() -> ProvisionPlan {
    let mut plan = test_plan();
    plan.repo_config.network_profile = Some("user".to_string());
    plan
}

const JAVA_PROXY: &str = "-Dhttps.proxyHost=zone-gateway.moatless-gateways.svc.cluster.local \
    -Dhttps.proxyPort=3128 -Dhttp.proxyHost=zone-gateway.moatless-gateways.svc.cluster.local \
    -Dhttp.proxyPort=3128 -Dhttp.nonProxyHosts=localhost|*.svc.cluster.local";

/// The JVM gets the zone proxy as flags, after any `JAVA_TOOL_OPTIONS` the
/// Workspace sets, and a zone without aliased hosts needs no trust bundle.
#[test]
fn a_shared_zone_pod_gets_java_proxy_flags_and_no_ca() {
    let config = shared_zone_config();
    let java = |plan: &ProvisionPlan| {
        let pod = build_pod(&config, "task-1", plan, None, None).unwrap();
        let env = sandbox_env(&pod);
        let values: Vec<_> = env
            .iter()
            .filter(|e| e.name == "JAVA_TOOL_OPTIONS")
            .filter_map(|e| e.value.clone())
            .collect();
        assert_eq!(values.len(), 1, "{values:?}");
        values[0].clone()
    };
    assert_eq!(java(&user_plan()), JAVA_PROXY);

    let mut plan = user_plan();
    plan.env_vars = Some(std::collections::HashMap::from([(
        "JAVA_TOOL_OPTIONS".to_string(),
        "-Xmx2g".to_string(),
    )]));
    assert_eq!(java(&plan), format!("-Xmx2g {JAVA_PROXY}"));

    let pod = build_pod(&config, "task-1", &user_plan(), None, None).unwrap();
    let spec = pod.spec.as_ref().unwrap();
    assert!(
        spec.init_containers
            .iter()
            .flatten()
            .all(|c| c.name != "prepare-zone-trust")
    );
    assert!(sandbox_env(&pod).iter().all(|e| e.name != "SSL_CERT_FILE"));
}

/// `dockerd` pulls through the zone's forward proxy.
#[test]
fn a_zone_dind_sidecar_uses_the_zone_proxy() {
    let mut plan = user_plan();
    plan.repo_config.docker_access = Some(true);
    let pod = build_pod(&shared_zone_config(), "task-1", &plan, None, None).unwrap();
    let dind = pod
        .spec
        .as_ref()
        .unwrap()
        .containers
        .iter()
        .find(|c| c.name == "dind")
        .unwrap();
    let value = |key: &str| {
        dind.env
            .iter()
            .flatten()
            .find(|e| e.name == key)
            .and_then(|e| e.value.clone())
    };
    assert_eq!(
        value("HTTPS_PROXY").as_deref(),
        Some("http://zone-gateway.moatless-gateways.svc.cluster.local:3128")
    );
    assert_eq!(
        value("NO_PROXY").as_deref(),
        Some("localhost,.svc.cluster.local,10.0.0.0/8")
    );
    assert_eq!(value("DOCKER_TLS_CERTDIR").as_deref(), Some(""));
}

/// A privileged zone refuses the `dind` sidecar; an ordinary zone keeps it.
#[test]
fn a_privileged_zone_refuses_docker_access() {
    let mut plan = smoke_plan();
    plan.repo_config.docker_access = Some(true);
    let err = build_pod(&zone_config(true, None), "task-1", &plan, None, None).unwrap_err();
    assert!(err.contains("refuses dockerAccess"), "{err}");
    assert!(build_pod(&zone_config(false, None), "task-1", &plan, None, None).is_ok());
}

/// A profile that names no zone gets no aliases and no trust bundle.
#[test]
fn a_pod_outside_every_zone_is_unchanged() {
    let pod = build_pod(&zone_config(true, None), "task-1", &test_plan(), None, None).unwrap();
    let labels = pod.metadata.labels.as_ref().unwrap();
    assert!(!labels.contains_key("moatless.io/egress-zone"));
    let spec = pod.spec.as_ref().unwrap();
    assert!(spec.host_aliases.is_none());
    assert!(
        spec.init_containers
            .iter()
            .flatten()
            .all(|c| c.name != "prepare-zone-trust")
    );
}
