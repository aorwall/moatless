//! What an egress zone adds to a pod: the gateway env, `/etc/hosts` aliases in
//! place of DNS, and a trust bundle holding the zone's private CA.

use k8s_openapi::api::core::v1::{ConfigMapVolumeSource, HostAlias};
use moatless_core::egress_zones::EgressZone;

use super::env::env_var;
use super::placement::resolve_sandbox_image;
use super::security::app_security_context;
use super::*;

/// Where the zone CA `ConfigMap` is mounted, holding `ca.crt`.
const ZONE_CA_DIR: &str = "/etc/moatless/zone-ca";
/// Where the `prepare-zone-trust` init container writes the image's bundle
/// plus the zone CA.
const ZONE_TRUST_DIR: &str = "/etc/moatless/zone-trust";
/// The image's system bundle; Debian and Ubuntu path.
const SYSTEM_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// The zone this plan's network profile selects, if any.
pub(super) fn zone_for<'a>(config: &'a Config, plan: &ProvisionPlan) -> Option<&'a EgressZone> {
    let profile = plan.repo_config.network_profile.as_deref()?;
    config.sandbox.egress_zones.get(profile)
}

/// Refuses `dockerAccess` in a privileged zone (see [`EgressZone::privileged`]).
///
/// Every path that starts a pod calls this, as it does
/// [`super::validate_service_account`].
pub(crate) fn validate_zone(config: &Config, plan: &ProvisionPlan) -> Result<(), String> {
    if zone_for(config, plan).is_some_and(|zone| zone.privileged)
        && super::containers::docker_access_enabled(plan)
    {
        return Err(format!(
            "networkProfile '{}' is a privileged egress zone, which refuses dockerAccess",
            plan.repo_config
                .network_profile
                .as_deref()
                .unwrap_or_default()
        ));
    }
    Ok(())
}

/// The sandbox container's zone env. `NO_PROXY` keeps the aliased hosts off
/// the forward proxy: the gateway serves them on 443 itself.
pub(super) fn zone_env(config: &Config, zone: &EgressZone) -> Vec<EnvVar> {
    let mut env = Vec::new();
    if let Some(proxy_url) = &zone.proxy_url {
        for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
            env.push(env_var(key, proxy_url));
        }
        let no_proxy = std::iter::once(config.sandbox.egress_proxy_no_proxy.as_str())
            .chain(zone.host_aliases.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(",");
        env.push(env_var("NO_PROXY", &no_proxy));
        env.push(env_var("no_proxy", &no_proxy));
    }
    if let Some(upstream) = &zone.relay_upstream {
        env.push(env_var("SERVICE_RELAY_UPSTREAM", upstream));
    }
    if zone.ca_config_map.is_some() {
        let bundle = format!("{ZONE_TRUST_DIR}/ca-bundle.crt");
        // The AWS CLI reads its own bundle unless AWS_CA_BUNDLE names one.
        for key in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "AWS_CA_BUNDLE"] {
            env.push(env_var(key, &bundle));
        }
        env.push(env_var(
            "NODE_EXTRA_CA_CERTS",
            &format!("{ZONE_CA_DIR}/ca.crt"),
        ));
    }
    env.extend(zone.env.iter().map(|(key, value)| env_var(key, value)));
    env
}

/// The pod's `hostAliases`: the gateway and its TLS hosts to the gateway's
/// IP, the backend's in-cluster name to its IP, and the API server's names to
/// its IP, since the sandbox kubeconfig names `kubernetes.default.svc`.
pub(super) fn zone_host_aliases(config: &Config, zone: &EgressZone) -> Vec<HostAlias> {
    let mut gateway_hosts = vec![zone.gateway_host.clone()];
    gateway_hosts.extend(zone.host_aliases.iter().cloned());
    let mut aliases = vec![HostAlias {
        ip: zone.cluster_ip.to_string(),
        hostnames: Some(gateway_hosts),
    }];
    if let Some(ip) = config.sandbox.egress_zones.backend_cluster_ip() {
        let host = &config.sandbox.backend_service_host;
        let namespace = &config.sandbox.namespace;
        aliases.push(HostAlias {
            ip: ip.to_string(),
            hostnames: Some(vec![format!("{host}.{namespace}.svc.cluster.local")]),
        });
    }
    if let Some(ip) = config.sandbox.egress_zones.api_server_ip() {
        aliases.push(HostAlias {
            ip: ip.to_string(),
            hostnames: Some(
                [
                    "kubernetes.default.svc.cluster.local",
                    "kubernetes.default.svc",
                    "kubernetes.default",
                ]
                .map(String::from)
                .to_vec(),
            ),
        });
    }
    aliases
}

/// The volumes, sandbox mounts and init container that build the trust bundle.
pub(super) struct ZoneTrust {
    pub volumes: Vec<Volume>,
    pub mounts: Vec<VolumeMount>,
    pub init: Container,
}

/// `SSL_CERT_FILE` replaces the system store rather than adding to it, so the
/// bundle is the image's own plus the zone CA: a tool reaching a real
/// certificate through the forward proxy must still verify it.
const TRUST_PREPARE: &str = r#"set -eu
cat "$1" "$2/ca.crt" > "$3/ca-bundle.crt""#;

/// `None` for a zone that names no CA.
pub(super) fn zone_trust(
    config: &Config,
    plan: &ProvisionPlan,
    zone: &EgressZone,
) -> Option<ZoneTrust> {
    let config_map = zone.ca_config_map.as_ref()?;
    let volumes = vec![
        Volume {
            name: "zone-ca".to_string(),
            config_map: Some(ConfigMapVolumeSource {
                name: config_map.clone(),
                ..Default::default()
            }),
            ..Default::default()
        },
        Volume {
            name: "zone-trust".to_string(),
            empty_dir: Some(EmptyDirVolumeSource {
                medium: Some("Memory".to_string()),
                size_limit: Some(Quantity("1Mi".to_string())),
            }),
            ..Default::default()
        },
    ];
    let mount = |name: &str, path: &str| VolumeMount {
        name: name.to_string(),
        mount_path: path.to_string(),
        read_only: Some(true),
        ..Default::default()
    };
    let envelope = BTreeMap::from([
        ("cpu".to_string(), Quantity("100m".to_string())),
        ("memory".to_string(), Quantity("64Mi".to_string())),
    ]);
    let init = Container {
        name: "prepare-zone-trust".to_string(),
        image: Some(resolve_sandbox_image(config, plan)),
        image_pull_policy: Some(config.sandbox.image_pull_policy.clone()),
        command: Some(
            [
                "sh",
                "-c",
                TRUST_PREPARE,
                "prepare-zone-trust",
                SYSTEM_BUNDLE,
                ZONE_CA_DIR,
                ZONE_TRUST_DIR,
            ]
            .map(str::to_string)
            .to_vec(),
        ),
        security_context: Some(app_security_context(config)),
        volume_mounts: Some(vec![
            mount("zone-ca", ZONE_CA_DIR),
            VolumeMount {
                read_only: None,
                ..mount("zone-trust", ZONE_TRUST_DIR)
            },
        ]),
        resources: Some(ResourceRequirements {
            limits: Some(envelope.clone()),
            requests: Some(envelope),
            ..Default::default()
        }),
        ..Default::default()
    };
    Some(ZoneTrust {
        volumes,
        mounts: vec![
            mount("zone-ca", ZONE_CA_DIR),
            mount("zone-trust", ZONE_TRUST_DIR),
        ],
        init,
    })
}
