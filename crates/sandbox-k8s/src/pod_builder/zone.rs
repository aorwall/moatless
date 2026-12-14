//! What an egress zone adds to a pod: the gateway env, `/etc/hosts` aliases in
//! place of DNS, and a trust bundle holding the zone's private CA.

use k8s_openapi::api::core::v1::{
    ConfigMapVolumeSource, HostAlias, PodDNSConfig, PodDNSConfigOption,
};
use moatless_core::egress_zones::{DnsMode, EgressZone};

use super::env::env_var;
use super::placement::resolve_sandbox_image;
use super::security::app_security_context;
use super::*;

/// Set on every pod whose network profile names an egress zone, to the zone.
pub(crate) const EGRESS_ZONE_LABEL: &str = "moatless.io/egress-zone";

/// Where the zone CA `ConfigMap` is mounted, holding `ca.crt`.
const ZONE_CA_DIR: &str = "/etc/moatless/zone-ca";
/// Where the `prepare-zone-trust` init container writes the image's bundle
/// plus the zone CA.
const ZONE_TRUST_DIR: &str = "/etc/moatless/zone-trust";
/// The image's system bundle; Debian and Ubuntu path.
const SYSTEM_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
/// The JDK's `cacerts` plus the zone CA, in [`ZONE_TRUST_DIR`]. Absent when
/// the image has no `keytool`; the JVM then falls back to its own `cacerts`.
const JAVA_TRUST_STORE: &str = "java-cacerts";
/// The JDK's well-known default; the store holds only public certificates.
const JAVA_TRUST_STORE_PASSWORD: &str = "changeit";

/// The zone this plan's network profile selects, if any.
pub(super) fn zone_for<'a>(config: &'a Config, plan: &ProvisionPlan) -> Option<&'a EgressZone> {
    let profile = plan.repo_config.network_profile.as_deref()?;
    config.sandbox.profiles.zone(profile)
}

/// Refuses `dockerAccess` in a sealed zone (see [`EgressZone::sealed`]).
///
/// Every path that starts a pod calls this, as it does
/// [`super::validate_service_account`].
pub(crate) fn validate_zone(config: &Config, plan: &ProvisionPlan) -> Result<(), String> {
    if zone_for(config, plan).is_some_and(|zone| zone.sealed)
        && super::containers::docker_access_enabled(plan)
    {
        return Err(format!(
            "sandbox profile '{}' has a sealed egress zone, which refuses dockerAccess",
            plan.repo_config
                .network_profile
                .as_deref()
                .unwrap_or_default()
        ));
    }
    Ok(())
}

/// The sandbox container's zone env.
pub(super) fn zone_env(zone: &EgressZone) -> Vec<EnvVar> {
    let mut env = zone_proxy_env(zone);
    if zone.ca_config_map.is_some() {
        let bundle = format!("{ZONE_TRUST_DIR}/ca-bundle.crt");
        // The AWS CLI reads its own bundle unless AWS_CA_BUNDLE names one.
        for key in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "AWS_CA_BUNDLE"] {
            env.push(env_var(key, &bundle));
        }
        let ca = format!("{ZONE_CA_DIR}/ca.crt");
        env.push(env_var("NODE_EXTRA_CA_CERTS", &ca));
        // The sandbox adds it to Chromium's NSS database at start.
        env.push(env_var("MOATLESS_ZONE_CA_FILE", &ca));
    }
    env.extend(zone.env.iter().map(|(key, value)| env_var(key, value)));
    env
}

/// The `dind` sidecar's zone env and mounts: the proxy, plus the trust bundle
/// as `SSL_CERT_FILE`, which `dockerd`'s Go TLS reads in place of the system
/// store. Without the bundle every registry pull through the gateway fails
/// with `x509: certificate signed by unknown authority`.
pub(super) fn zone_dind_env_and_mounts(zone: &EgressZone) -> (Vec<EnvVar>, Vec<VolumeMount>) {
    let mut env = zone_proxy_env(zone);
    let mut mounts = Vec::new();
    if zone.ca_config_map.is_some() {
        env.push(env_var(
            "SSL_CERT_FILE",
            &format!("{ZONE_TRUST_DIR}/ca-bundle.crt"),
        ));
        mounts.push(VolumeMount {
            name: "zone-trust".to_string(),
            mount_path: ZONE_TRUST_DIR.to_string(),
            read_only: Some(true),
            ..Default::default()
        });
    }
    (env, mounts)
}

/// The forward-proxy env, for the sandbox and the `dind` sidecar alike; empty
/// without [`EgressZone::proxy_url`].
fn zone_proxy_env(zone: &EgressZone) -> Vec<EnvVar> {
    let Some(proxy_url) = &zone.proxy_url else {
        return Vec::new();
    };
    let no_proxy = zone_no_proxy(zone);
    let mut env: Vec<EnvVar> = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .into_iter()
        .map(|key| env_var(key, proxy_url))
        .collect();
    env.push(env_var("NO_PROXY", &no_proxy));
    env.push(env_var("no_proxy", &no_proxy));
    env
}

/// [`EgressZone::no_proxy`] plus the aliased hosts, which the gateway serves
/// on 443 itself rather than through `CONNECT`.
fn zone_no_proxy(zone: &EgressZone) -> String {
    std::iter::once(zone.no_proxy())
        .chain(zone.host_aliases.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(",")
}

/// The JVM's zone flags: the JVM reads neither `HTTPS_PROXY` nor
/// `SSL_CERT_FILE`. `None` for a zone with no proxy and no CA.
fn java_zone_options(zone: &EgressZone) -> Option<String> {
    let trust = zone.ca_config_map.as_ref().map(|_| {
        format!(
            "-Djavax.net.ssl.trustStore={ZONE_TRUST_DIR}/{JAVA_TRUST_STORE} \
             -Djavax.net.ssl.trustStorePassword={JAVA_TRUST_STORE_PASSWORD}"
        )
    });
    let options = [java_proxy_options(zone), trust]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    (!options.is_empty()).then(|| options.join(" "))
}

/// The JVM's proxy flags. A CIDR in `NO_PROXY` has no `http.nonProxyHosts`
/// form, so it is left out.
fn java_proxy_options(zone: &EgressZone) -> Option<String> {
    let url = zone.proxy_url.as_deref()?;
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, port),
        _ if scheme.eq_ignore_ascii_case("https") => (authority, "443"),
        _ => (authority, "80"),
    };
    let non_proxy = zone_no_proxy(zone)
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && !entry.contains('/'))
        .map(|entry| match entry.strip_prefix('.') {
            Some(domain) => format!("*.{domain}"),
            None => entry.to_string(),
        })
        .collect::<Vec<_>>()
        .join("|");
    Some(format!(
        "-Dhttps.proxyHost={host} -Dhttps.proxyPort={port} -Dhttp.proxyHost={host} \
         -Dhttp.proxyPort={port} -Dhttp.nonProxyHosts={non_proxy}"
    ))
}

/// Appends the zone's [`java_zone_options`] to the last `JAVA_TOOL_OPTIONS`
/// in `env`, or adds it. Call it after every other env source: the JVM keeps
/// the last value of a repeated `-D`, so the zone's flags win.
pub(super) fn merge_java_zone_options(env: &mut Vec<EnvVar>, zone: &EgressZone) {
    const KEY: &str = "JAVA_TOOL_OPTIONS";
    let Some(options) = java_zone_options(zone) else {
        return;
    };
    let existing = env
        .iter()
        .rev()
        .find(|e| e.name == KEY)
        .and_then(|e| e.value.clone())
        .filter(|value| !value.trim().is_empty());
    env.retain(|e| e.name != KEY);
    let value = existing.map_or_else(|| options.clone(), |value| format!("{value} {options}"));
    env.push(env_var(KEY, &value));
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
    if let Some(ip) = config.sandbox.profiles.backend_cluster_ip() {
        let host = &config.sandbox.backend_service_host;
        let namespace = &config.sandbox.namespace;
        aliases.push(HostAlias {
            ip: ip.to_string(),
            hostnames: Some(vec![format!("{host}.{namespace}.svc.cluster.local")]),
        });
    }
    if let Some(ip) = config.sandbox.profiles.api_server_ip() {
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

/// The DNS of a [`DnsMode::Gateway`] pod: its zone gateway's resolver
/// alone, with the cluster's search path so short Service names
/// still resolve. Pair it with `dnsPolicy: None`.
pub(super) fn zone_dns(config: &Config, zone: &EgressZone) -> Option<PodDNSConfig> {
    (zone.dns == DnsMode::Gateway).then(|| PodDNSConfig {
        nameservers: Some(vec![zone.cluster_ip.to_string()]),
        searches: Some(vec![
            format!("{}.svc.cluster.local", config.sandbox.namespace),
            "svc.cluster.local".to_string(),
            "cluster.local".to_string(),
        ]),
        options: Some(vec![PodDNSConfigOption {
            name: Some("ndots".to_string()),
            value: Some("5".to_string()),
        }]),
    })
}

/// The volumes, sandbox mounts and init container that build the trust bundle.
pub(super) struct ZoneTrust {
    pub volumes: Vec<Volume>,
    pub mounts: Vec<VolumeMount>,
    pub init: Container,
}

/// `SSL_CERT_FILE` replaces the system store rather than adding to it, so the
/// bundle is the image's own plus the zone CA: a tool reaching a real
/// certificate through the forward proxy must still verify it. The `chmod`:
/// a JDK's `cacerts` is often read-only, `cp` keeps that mode, and `keytool`
/// then fails to save after reporting the certificate added.
const TRUST_PREPARE: &str = r#"set -eu
cat "$1" "$2/ca.crt" > "$3/ca-bundle.crt"
if keytool=$(command -v keytool); then
  home=$(dirname "$(dirname "$(readlink -f "$keytool")")")
  cacerts=$home/lib/security/cacerts
  [ -e "$cacerts" ] || cacerts=$home/jre/lib/security/cacerts
  cp -L "$cacerts" "$3/$4.tmp" \
    && chmod u+w "$3/$4.tmp" \
    && keytool -J-Xmx32m -importcert -noprompt -alias moatless-zone-ca \
      -file "$2/ca.crt" -keystore "$3/$4.tmp" -storepass "$5" >/dev/null \
    && mv "$3/$4.tmp" "$3/$4" \
    || rm -f "$3/$4.tmp"
fi"#;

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
        // `keytool` starts a JVM; at 100m it takes about 20 seconds.
        ("cpu".to_string(), Quantity("500m".to_string())),
        // Covers the JVM's metaspace and code cache, which `-Xmx` does not cap:
        // an OOM kill fails the pod, not just `keytool`.
        ("memory".to_string(), Quantity("128Mi".to_string())),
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
                JAVA_TRUST_STORE,
                JAVA_TRUST_STORE_PASSWORD,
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
