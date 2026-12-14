//! What a plan's service account, network profile or egress zone changes on
//! the pod.

use super::fixtures::*;
use super::*;

/// A plan's `sandbox_service_account` overrides the global default SA, and
/// falls back to the global default (here `None`) when unset.
#[test]
fn a_plan_sandbox_service_account_overrides_global() {
    // Unset on the repo → falls back to the global default (None in test_config).
    let config = test_config();
    let plan = test_plan();
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert_eq!(
        pod.spec.as_ref().unwrap().service_account_name,
        None,
        "unset per-repo SA falls back to the global default"
    );

    // Set on the plan → wins even when a global default is configured.
    let mut config = test_config();
    config.sandbox.service_account_name = Some("global-default-sa".to_string());
    let config = with_profiles(config, r#"{"dev":{"serviceAccount":"moatless-dev"}}"#);
    let mut plan = test_plan();
    plan.repo_config.sandbox_service_account = Some("moatless-dev".to_string());
    let pod = build_pod(&config, "task-1", &plan, None, None).unwrap();
    assert_eq!(
        pod.spec.as_ref().unwrap().service_account_name.as_deref(),
        Some("moatless-dev"),
        "per-repo SA overrides the global default"
    );
}

/// Only a profile whose `ServiceAccount` has Kubernetes access mounts its
/// token, and no pod gets the namespace's service links, whatever its profile.
#[test]
fn every_profile_runs_without_service_links_and_only_kubernetes_access_mounts_a_token() {
    let mut config = test_config();
    config.sandbox.service_account_name = Some("moatless-sandbox".to_string());
    let config = with_profiles(
        config,
        r#"{"reader":{"serviceAccount":"moatless-cluster-reader","kubernetesAccess":true},
            "plain":{"serviceAccount":"moatless-plain"},
            "smoke":{"serviceAccount":"moatless-smoke","zone":{
            "gateway":"gw","gatewayHost":"smoke-gateway.moatless-gateways.svc.cluster.local",
            "clusterIp":"172.20.200.10","sealed":true}}}"#,
    );
    let cases = [
        (None, None, Some(false)),
        (Some("moatless-plain"), None, Some(false)),
        (Some("moatless-smoke"), Some("smoke"), Some(false)),
        (Some("moatless-cluster-reader"), None, None),
    ];
    for (account, zone, automount) in cases {
        let mut plan = test_plan();
        plan.repo_config.sandbox_service_account = account.map(str::to_string);
        plan.repo_config.network_profile = zone.map(str::to_string);
        let spec = build_pod(&config, "task-1", &plan, None, None)
            .unwrap()
            .spec
            .unwrap();
        assert_eq!(
            spec.automount_service_account_token, automount,
            "token for {account:?}"
        );
        assert_eq!(
            spec.enable_service_links,
            Some(false),
            "service links for {account:?}"
        );
    }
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

/// Sets `SANDBOX_PROFILES` (and the zone addresses) on a test config.
fn with_profiles(mut config: Config, profiles: &str) -> Config {
    let profiles = profiles.to_string();
    config.sandbox.profiles =
        moatless_core::sandbox_profiles::SandboxProfiles::from_env(|key| match key {
            "SANDBOX_PROFILES" => Some(profiles.clone()),
            "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20".to_string()),
            "KUBERNETES_SERVICE_HOST" => Some("172.20.0.1".to_string()),
            "EGRESS_AUTHZ_TOKEN" => Some("t".to_string()),
            _ => None,
        })
        .unwrap();
    config
}

/// A plan naming a service account no profile defines fails to build, the
/// deployment's default SA included: naming it mounts its token.
#[test]
fn a_service_account_of_no_profile_refuses_the_pod() {
    let mut config = test_config();
    config.sandbox.service_account_name = Some("moatless-sandbox".to_string());
    let config = with_profiles(
        config,
        r#"{"reader":{"serviceAccount":"moatless-cluster-reader"}}"#,
    );

    let mut plan = test_plan();
    plan.repo_config.sandbox_service_account = Some("moatless-backend".to_string());
    let err = build_pod(&config, "task-1", &plan, None, None).unwrap_err();
    assert!(err.contains("moatless-backend"), "{err}");

    plan.repo_config.sandbox_service_account = Some("moatless-sandbox".to_string());
    assert!(build_pod(&config, "task-1", &plan, None, None).is_err());

    plan.repo_config.sandbox_service_account = Some("moatless-cluster-reader".to_string());
    assert!(build_pod(&config, "task-1", &plan, None, None).is_ok());

    plan.repo_config.sandbox_service_account = None;
    assert!(build_pod(&test_config(), "task-1", &plan, None, None).is_ok());
    plan.repo_config.sandbox_service_account = Some("moatless-backend".to_string());
    assert!(
        build_pod(&test_config(), "task-1", &plan, None, None).is_err(),
        "no profiles admit no named account"
    );
}

fn zone_config(sealed: bool, proxy_url: Option<&str>) -> Config {
    let proxy = proxy_url.map_or_default(|url| format!(r#","proxyUrl":"{url}""#));
    with_profiles(
        test_config(),
        &format!(
            r#"{{"smoke":{{"serviceAccount":"moatless-smoke","zone":{{
            "gateway":"gw","gatewayHost":"smoke-gateway.moatless-gateways.svc.cluster.local",
            "clusterIp":"172.20.200.10",
            "hostAliases":["api.example.com"],"caConfigMap":"zone-ca","env":{{"AWS_REGION":"eu-north-1"}},
            "sealed":{sealed}{proxy}}}}}}}"#
        ),
    )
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
        value("MOATLESS_ZONE_CA_FILE").as_deref(),
        Some("/etc/moatless/zone-ca/ca.crt")
    );
    assert!(
        value("HTTPS_PROXY").is_none(),
        "a zone without proxyUrl sets no proxy"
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

/// Only a sealed zone withholds the deployment-wide sandbox env.
#[test]
fn a_sealed_zone_withholds_the_deployment_env() {
    let has_sccache = |sealed: bool| {
        let mut config = zone_config(sealed, None);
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
    shared_zone_config_with("cluster")
}

/// A `user` zone on the shared gateway with the given `dns` mode.
fn shared_zone_config_with(dns: &str) -> Config {
    with_profiles(
        test_config(),
        &format!(
            r#"{{"user":{{"serviceAccount":"moatless-user","zone":{{
            "gateway":"gw","gatewayHost":"zone-gateway.moatless-gateways.svc.cluster.local",
            "clusterIp":"172.20.0.51","dns":"{dns}",
            "proxyUrl":"http://zone-gateway.moatless-gateways.svc.cluster.local:3128",
            "noProxy":"localhost,.svc.cluster.local,10.0.0.0/8","allowedHosts":["pypi.org"]}}}}}}"#
        ),
    )
}

/// A `dns: gateway` zone's pod resolves through the gateway's resolver alone;
/// a `dns: cluster` or `none` zone keeps the pod's default.
#[test]
fn a_gateway_dns_zone_pod_resolves_through_the_gateway() {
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
    let (policy, config) = dns("gateway");
    assert_eq!(policy.as_deref(), Some("None"));
    let config = config.unwrap();
    assert_eq!(config.nameservers, Some(vec!["172.20.0.51".to_string()]));
    assert_eq!(
        config.searches.unwrap()[1..],
        ["svc.cluster.local", "cluster.local"]
    );
    assert_eq!(dns("cluster"), (None, None));
    assert_eq!(dns("none"), (None, None));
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
}

/// `dockerd` trusts the zone CA through the bundle the init container builds,
/// so a registry pull through the gateway verifies.
#[test]
fn a_zone_dind_sidecar_trusts_the_zone_ca() {
    let mut plan = smoke_plan();
    plan.repo_config.docker_access = Some(true);
    let pod = build_pod(&zone_config(false, None), "task-1", &plan, None, None).unwrap();
    let dind = pod
        .spec
        .as_ref()
        .unwrap()
        .containers
        .iter()
        .find(|c| c.name == "dind")
        .unwrap();
    assert_eq!(
        dind.env
            .iter()
            .flatten()
            .find(|e| e.name == "SSL_CERT_FILE")
            .and_then(|e| e.value.as_deref()),
        Some("/etc/moatless/zone-trust/ca-bundle.crt")
    );
    let mount = dind
        .volume_mounts
        .iter()
        .flatten()
        .find(|m| m.name == "zone-trust")
        .unwrap();
    assert_eq!(mount.mount_path, "/etc/moatless/zone-trust");
    assert_eq!(mount.read_only, Some(true));
}

/// A sealed zone refuses the `dind` sidecar; an ordinary zone keeps it.
#[test]
fn a_sealed_zone_refuses_docker_access() {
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

/// The T3 client resolves a shell's `file://<host>/…` link against one
/// hostname, so every pod reports the same one rather than its own name.
#[test]
fn every_pod_runs_under_the_shared_sandbox_hostname() {
    let pod = build_pod(&test_config(), "task-1", &test_plan(), None, None).unwrap();

    assert_eq!(
        pod.spec.unwrap().hostname.as_deref(),
        Some(moatless_types::sandbox::SANDBOX_HOSTNAME)
    );
}
