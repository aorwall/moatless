//! Egress zones: network profiles whose sandboxes reach the outside only
//! through one zone gateway, which authorizes each request with the backend.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::Deserialize;

/// One zone, keyed by the network profile that selects it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressZone {
    /// The zone gateway's Service name, aliased to [`Self::cluster_ip`] in the
    /// pod's `/etc/hosts`, so a pod without DNS reaches it.
    pub gateway_host: String,
    /// The zone gateway Service's fixed `clusterIP`.
    pub cluster_ip: IpAddr,
    /// Set as `HTTPS_PROXY`, for a zone that forwards HTTP `CONNECT`.
    pub proxy_url: Option<String>,
    /// Set as `SERVICE_RELAY_UPSTREAM`, for a zone that serves `/proxy/{service}`.
    pub relay_upstream: Option<String>,
    /// Hosts the gateway terminates TLS for, aliased to [`Self::cluster_ip`]
    /// so tools call their real URLs.
    #[serde(default)]
    pub host_aliases: Vec<String>,
    /// The `ConfigMap` holding `ca.crt`, the private CA the gateway's
    /// certificates for [`Self::host_aliases`] chain to.
    pub ca_config_map: Option<String>,
    /// A privileged zone reaches production, so its pods refuse
    /// `dockerAccess`: the privileged `dind` sidecar could reach node
    /// networking, which breaks the source-IP identity the gateway relies on.
    #[serde(default)]
    pub privileged: bool,
    /// Extra sandbox env, such as `AWS_SHARED_CREDENTIALS_FILE` for the
    /// placeholder profiles a signing gateway reads. Only `AWS_*` keys, so a
    /// zone never overrides the pod's own env.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The zone's pods may resolve names. Refused in a privileged zone, where
    /// DNS is a channel out that bypasses the gateway.
    #[serde(default)]
    pub dns: bool,
    /// Host patterns a `CONNECT` tunnel may open (see [`host_matches`]).
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// Ports a `CONNECT` tunnel may open.
    #[serde(default = "default_allowed_ports")]
    pub allowed_ports: Vec<u16>,
    /// `NO_PROXY` for [`Self::proxy_url`]; [`DEFAULT_NO_PROXY`] when unset.
    pub no_proxy: Option<String>,
    /// The zone's pods use the shared zone gateway, which sends no `zone`
    /// context extension: the backend takes the zone from the caller pod's
    /// profile. Refused in a privileged zone, whose gateway holds credentials.
    #[serde(default)]
    pub shared_gateway: bool,
    /// A forwarded connection outside [`Self::allowed_hosts`] or
    /// [`Self::allowed_ports`] is allowed and logged with the reason it would
    /// be refused, to learn the zone's allowlist. Refused in a privileged zone.
    #[serde(default)]
    pub observe: bool,
    /// The first day [`Self::observe`] no longer applies, so the zone enforces
    /// from that date without a redeploy. Needs `observe`.
    #[serde(default)]
    pub observe_until: Option<chrono::NaiveDate>,
    /// The zone's pods resolve through their gateway's resolver, which answers
    /// every outside name with [`Self::cluster_ip`], so a tool that ignores
    /// `HTTPS_PROXY` still reaches the gateway. Not with [`Self::dns`]; refused
    /// in a privileged zone, as the resolver forwards reverse lookups out.
    #[serde(default)]
    pub steer_dns: bool,
}

/// The `NO_PROXY` a zone's proxy env carries unless the zone sets its own:
/// localhost, the cluster domain, RFC 1918 and the link-local metadata IP.
pub const DEFAULT_NO_PROXY: &str = "localhost,127.0.0.1,::1,.svc,.svc.cluster.local,\
    .cluster.local,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.169.254,kubernetes.default";

fn default_allowed_ports() -> Vec<u16> {
    vec![443]
}

/// True iff `pattern` is a lowercase host, or a `.suffix` of one.
pub fn is_host_pattern(pattern: &str) -> bool {
    let name = pattern.strip_prefix('.').unwrap_or(pattern);
    !name.is_empty()
        && name.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// True iff `host` matches `pattern`: `.suffix` matches `suffix` and every
/// subdomain, any other pattern only itself.
/// Compares ASCII case-insensitively.
pub fn host_matches(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix('.') {
        Some(domain) => {
            host.eq_ignore_ascii_case(domain)
                || host.len() > pattern.len()
                    && host.is_char_boundary(host.len() - pattern.len())
                    && host[host.len() - pattern.len()..].eq_ignore_ascii_case(pattern)
        }
        None => host.eq_ignore_ascii_case(pattern),
    }
}

fn is_aws_env(key: &str) -> bool {
    key.strip_prefix("AWS_").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

impl EgressZone {
    /// True iff `url`'s host is [`Self::gateway_host`] or [`Self::cluster_ip`],
    /// the only names a zone pod resolves for the gateway.
    fn names_itself(&self, url: &str) -> bool {
        let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host = match authority.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
            _ => authority,
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case(&self.gateway_host)
            || host.parse::<IpAddr>().is_ok_and(|ip| ip == self.cluster_ip)
    }

    /// True iff a refusal on `today` (UTC) is logged rather than enforced.
    pub fn observes(&self, today: chrono::NaiveDate) -> bool {
        self.observe && self.observe_until.is_none_or(|until| today < until)
    }

    /// The sandbox's `NO_PROXY` base, before the aliased hosts.
    pub fn no_proxy(&self) -> &str {
        self.no_proxy.as_deref().unwrap_or(DEFAULT_NO_PROXY)
    }

    /// True iff a `CONNECT` tunnel to `host` matches [`Self::allowed_hosts`].
    pub fn allows_host(&self, host: &str) -> bool {
        self.allowed_hosts
            .iter()
            .any(|pattern| host_matches(pattern, host))
    }

    fn check(&self) -> Result<(), String> {
        if self.gateway_host.trim().is_empty() {
            return Err("has no gatewayHost".to_string());
        }
        if self.ca_config_map.is_none() && !self.host_aliases.is_empty() {
            return Err(
                "aliases hosts but names no caConfigMap, so no tool would trust \
                        the gateway's certificates"
                    .to_string(),
            );
        }
        if let Some(key) = self.env.keys().find(|key| !is_aws_env(key)) {
            return Err(format!("env key {key} is not an AWS_* name"));
        }
        for (key, url) in [
            ("proxyUrl", &self.proxy_url),
            ("relayUpstream", &self.relay_upstream),
        ] {
            if url.as_deref().is_some_and(|url| !self.names_itself(url)) {
                return Err(format!(
                    "{key} must name gatewayHost or clusterIp: the gateway has no other \
                     name in a zone pod"
                ));
            }
        }
        if self.privileged && self.dns {
            return Err("is privileged, so it refuses dns".to_string());
        }
        if self.privileged && self.shared_gateway {
            return Err(
                "is privileged, so it refuses sharedGateway: its gateway holds credentials"
                    .to_string(),
            );
        }
        if self.shared_gateway
            && (!self.host_aliases.is_empty()
                || self.relay_upstream.is_some()
                || self.ca_config_map.is_some())
        {
            return Err(
                "sets sharedGateway, whose gateway terminates no TLS and serves no \
                        relay, so it refuses hostAliases, relayUpstream and caConfigMap"
                    .to_string(),
            );
        }
        if self.observe && self.privileged {
            return Err("is privileged, so it refuses observe".to_string());
        }
        if self.observe_until.is_some() && !self.observe {
            return Err("sets observeUntil, which needs observe".to_string());
        }
        if self.privileged && self.steer_dns {
            return Err(
                "is privileged, so it refuses steerDns: its resolver forwards reverse and \
                 passthrough lookups out of the cluster"
                    .to_string(),
            );
        }
        if self.steer_dns && self.dns {
            return Err(
                "sets steerDns, which refuses dns: the cluster DNS would resolve around \
                 the gateway's resolver"
                    .to_string(),
            );
        }
        if let Some(pattern) = self.allowed_hosts.iter().find(|p| !is_host_pattern(p)) {
            return Err(format!(
                "allowedHosts entry `{pattern}` is not a lowercase host or .suffix"
            ));
        }
        Ok(())
    }
}

/// Every zone this deployment defines, the backend address zone pods use, and
/// where the backend serves the zone gateways' `ext_authz` checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressZones {
    zones: BTreeMap<String, EgressZone>,
    /// The backend Service's `clusterIP`, aliased to its in-cluster name in a
    /// zone pod. `None` leaves a zone pod unable to reach the backend.
    backend_cluster_ip: Option<IpAddr>,
    /// `KUBERNETES_SERVICE_HOST`, which every pod gets. `None` outside a cluster.
    api_server_ip: Option<IpAddr>,
    /// `None` while no zone is defined.
    authz: Option<EgressAuthzConfig>,
}

/// The `ext_authz` listener the zone gateways call.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressAuthzConfig {
    /// Env `EGRESS_AUTHZ_PORT` (default 50053). Its own port, deliberately
    /// rather than the sandbox gRPC port: every sandbox policy admits that
    /// one, and a sandbox calling `Check` itself could claim any source IP.
    pub port: u16,
    /// Env `EGRESS_AUTHZ_TOKEN`: the bearer every gateway sends as gRPC
    /// metadata.
    pub token: String,
}

impl std::fmt::Debug for EgressAuthzConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressAuthzConfig")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// The default [`EgressAuthzConfig::port`].
const DEFAULT_AUTHZ_PORT: u16 = 50053;

impl EgressZones {
    /// Reads `SANDBOX_EGRESS_ZONES` (a JSON object from profile to zone),
    /// `K8S_BACKEND_SERVICE_IP`, `EGRESS_AUTHZ_PORT` and `EGRESS_AUTHZ_TOKEN`
    /// through `env`; blank is unset. A malformed or missing value is an error.
    pub fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let set = |key: &str| env(key).filter(|value| !value.trim().is_empty());
        let zones: BTreeMap<String, EgressZone> = match set("SANDBOX_EGRESS_ZONES") {
            None => return Ok(Self::default()),
            Some(raw) => {
                serde_json::from_str(&raw).map_err(|e| format!("SANDBOX_EGRESS_ZONES: {e}"))?
            }
        };
        for (profile, zone) in &zones {
            zone.check()
                .map_err(|e| format!("SANDBOX_EGRESS_ZONES: {profile} {e}"))?;
        }
        if zones.is_empty() {
            return Ok(Self::default());
        }
        let backend_cluster_ip = set("K8S_BACKEND_SERVICE_IP")
            .ok_or(
                "SANDBOX_EGRESS_ZONES is set but K8S_BACKEND_SERVICE_IP is not: a privileged \
                 zone pod has no DNS, so it reaches the backend only by that address",
            )?
            .trim()
            .parse()
            .map_err(|e| format!("K8S_BACKEND_SERVICE_IP: {e}"))?;
        let token = set("EGRESS_AUTHZ_TOKEN").ok_or(
            "SANDBOX_EGRESS_ZONES is set but EGRESS_AUTHZ_TOKEN is not: the zone gateways \
             authenticate to the backend with it",
        )?;
        let port = match set("EGRESS_AUTHZ_PORT") {
            None => DEFAULT_AUTHZ_PORT,
            Some(raw) => raw
                .trim()
                .parse()
                .map_err(|e| format!("EGRESS_AUTHZ_PORT: {e}"))?,
        };
        let api_server_ip = set("KUBERNETES_SERVICE_HOST").and_then(|ip| ip.trim().parse().ok());
        Ok(Self {
            zones,
            backend_cluster_ip: Some(backend_cluster_ip),
            api_server_ip,
            authz: Some(EgressAuthzConfig { port, token }),
        })
    }

    /// The zone `profile` selects, if any. Compares untrimmed, like the label.
    pub fn get(&self, profile: &str) -> Option<&EgressZone> {
        self.zones.get(profile)
    }

    /// Every zone's profile.
    pub fn profiles(&self) -> impl Iterator<Item = &str> {
        self.zones.keys().map(String::as_str)
    }

    pub fn backend_cluster_ip(&self) -> Option<IpAddr> {
        self.backend_cluster_ip
    }

    /// The `kubernetes` Service IP, which a zone pod reaches by hostAliases.
    pub fn api_server_ip(&self) -> Option<IpAddr> {
        self.api_server_ip
    }

    /// `None` while no zone is defined, so no listener is served.
    pub fn authz(&self) -> Option<&EgressAuthzConfig> {
        self.authz.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMOKE: &str = r#"{"soaplabs-smoke":{
        "gatewayHost":"soaplabs-smoke-gateway.moatless-gateways.svc.cluster.local",
        "clusterIp":"172.20.200.10",
        "hostAliases":["api.ts.prod.soaplabs.com","soaplabs.app.ts.prod.soaplabs.com"],
        "caConfigMap":"moatless-zone-ca","privileged":true}}"#;

    fn parse(vars: &[(&str, &str)]) -> Result<EgressZones, String> {
        EgressZones::from_env(|key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        })
    }

    fn with_zones(zones: &str) -> Result<EgressZones, String> {
        parse(&[
            ("SANDBOX_EGRESS_ZONES", zones),
            ("K8S_BACKEND_SERVICE_IP", "172.20.0.20"),
            ("EGRESS_AUTHZ_TOKEN", "t0ken"),
            ("KUBERNETES_SERVICE_HOST", "172.20.0.1"),
        ])
    }

    #[test]
    fn a_zone_is_read_by_its_profile() {
        let zones = with_zones(SMOKE).unwrap();
        let zone = zones.get("soaplabs-smoke").unwrap();
        assert!(zone.privileged);
        assert_eq!(zone.cluster_ip.to_string(), "172.20.200.10");
        assert_eq!(zone.host_aliases.len(), 2);
        assert!(zone.proxy_url.is_none());
        assert_eq!(zones.profiles().collect::<Vec<_>>(), ["soaplabs-smoke"]);
        assert!(zones.get("sealed-egress").is_none());
        let authz = zones.authz().unwrap();
        assert_eq!(authz.port, 50053);
        assert!(!format!("{authz:?}").contains("t0ken"));
    }

    #[test]
    fn blank_is_no_zones_and_no_listener() {
        let zones = parse(&[("SANDBOX_EGRESS_ZONES", " ")]).unwrap();
        assert_eq!(zones, EgressZones::default());
        assert!(zones.authz().is_none());
    }

    #[test]
    fn a_malformed_or_incomplete_zone_is_refused() {
        assert!(with_zones(r#"{"z":{"gatewayHost":"g"}}"#).is_err());
        assert!(with_zones(r#"{"z":{"gatewayHost":"g","clusterIp":"nope"}}"#).is_err());
        assert!(
            with_zones(r#"{"z":{"gatewayHost":"g","clusterIp":"10.0.0.1","tls":true}}"#).is_err()
        );
        let no_ca = r#"{"z":{"gatewayHost":"g","clusterIp":"10.0.0.1","hostAliases":["a"]}}"#;
        assert!(with_zones(no_ca).unwrap_err().contains("caConfigMap"));
    }

    #[test]
    fn the_api_server_ip_comes_from_kubernetes_service_host() {
        let zones = with_zones(SMOKE).unwrap();
        assert_eq!(zones.api_server_ip().unwrap().to_string(), "172.20.0.1");
    }

    #[test]
    fn a_zone_env_takes_aws_keys_only() {
        let zone = |env: &str| {
            with_zones(&format!(
                r#"{{"z":{{"gatewayHost":"g","clusterIp":"10.0.0.1","env":{env}}}}}"#
            ))
        };
        let zones = zone(r#"{"AWS_REGION":"eu-north-1"}"#).unwrap();
        assert_eq!(zones.get("z").unwrap().env["AWS_REGION"], "eu-north-1");
        assert!(
            zone(r#"{"HTTPS_PROXY":"x"}"#)
                .unwrap_err()
                .contains("HTTPS_PROXY")
        );
        assert!(zone(r#"{"AWS_":"x"}"#).is_err());
    }

    #[test]
    fn a_gateway_url_must_name_the_gateway() {
        let zone = |key: &str, url: &str| {
            with_zones(&format!(
                r#"{{"z":{{"gatewayHost":"gw.ns.svc.cluster.local","clusterIp":"10.0.0.1","{key}":"{url}"}}}}"#
            ))
        };
        assert!(zone("relayUpstream", "http://gw.ns.svc.cluster.local:8080").is_ok());
        assert!(zone("proxyUrl", "http://10.0.0.1:3128").is_ok());
        let err = zone("relayUpstream", "http://gw:8080").unwrap_err();
        assert!(err.contains("relayUpstream"), "{err}");
        assert!(zone("proxyUrl", "http://squid:3128").is_err());
    }

    #[test]
    fn a_suffix_matches_the_domain_and_its_subdomains() {
        assert!(host_matches(".github.com", "github.com"));
        assert!(host_matches(".github.com", "API.github.com"));
        assert!(!host_matches(".github.com", "evilgithub.com"));
        assert!(host_matches("pypi.org", "PyPI.org"));
        assert!(!host_matches("pypi.org", "files.pypi.org"));
        assert!(!host_matches(".s3.eu-north-1.amazonaws.com", "ö.com"));
        assert!(is_host_pattern(".s3.eu-north-1.amazonaws.com"));
        assert!(is_host_pattern("pypi.org"));
        for bad in [
            "",
            ".",
            "PyPI.org",
            "*.github.com",
            "a..b",
            "-a.com",
            "a.com.",
            "a.com:443",
        ] {
            assert!(!is_host_pattern(bad), "{bad}");
        }
    }

    #[test]
    fn a_shared_zone_reads_its_allowlist_and_defaults() {
        let zones = with_zones(
            r#"{"user":{"gatewayHost":"gw","clusterIp":"10.0.0.1","proxyUrl":"http://gw:3128",
                "sharedGateway":true,"dns":true,"allowedHosts":[".github.com"]}}"#,
        )
        .unwrap();
        let zone = zones.get("user").unwrap();
        assert!(zone.shared_gateway && zone.dns);
        assert_eq!(zone.allowed_ports, [443]);
        assert_eq!(zone.no_proxy(), DEFAULT_NO_PROXY);
        assert!(zone.allows_host("api.github.com"));
        assert!(!zone.allows_host("example.com"));
    }

    #[test]
    fn a_privileged_zone_refuses_dns_and_the_shared_gateway() {
        let zone = |extra: &str| {
            with_zones(&format!(
                r#"{{"z":{{"gatewayHost":"g","clusterIp":"10.0.0.1","privileged":true,{extra}}}}}"#
            ))
        };
        assert!(zone(r#""dns":true"#).unwrap_err().contains("dns"));
        assert!(
            zone(r#""sharedGateway":true"#)
                .unwrap_err()
                .contains("sharedGateway")
        );
        assert!(
            zone(r#""allowedHosts":["Example.com"]"#)
                .unwrap_err()
                .contains("Example.com")
        );
    }

    #[test]
    fn a_shared_zone_refuses_what_only_its_own_gateway_serves() {
        let zone = |extra: &str| {
            with_zones(&format!(
                r#"{{"z":{{"gatewayHost":"g","clusterIp":"10.0.0.1","sharedGateway":true,{extra}}}}}"#
            ))
        };
        for extra in [
            r#""hostAliases":["api.example.com"],"caConfigMap":"ca""#,
            r#""relayUpstream":"http://g:8080""#,
            r#""caConfigMap":"ca""#,
        ] {
            assert!(
                zone(extra).unwrap_err().contains("sharedGateway"),
                "{extra}"
            );
        }
    }

    #[test]
    fn a_privileged_zone_does_not_observe() {
        let zone = |privileged: bool| {
            with_zones(&format!(
                r#"{{"z":{{"gatewayHost":"g","clusterIp":"10.0.0.1","privileged":{privileged},"observe":true}}}}"#
            ))
        };
        assert!(zone(false).is_ok());
        assert!(zone(true).unwrap_err().contains("observe"));
    }

    #[test]
    fn observe_until_ends_observing_on_its_date() {
        let zones = with_zones(
            r#"{"z":{"gatewayHost":"g","clusterIp":"10.0.0.1","observe":true,"observeUntil":"2026-12-15"}}"#,
        )
        .unwrap();
        let zone = zones.get("z").unwrap();
        let day = |d: &str| d.parse::<chrono::NaiveDate>().unwrap();
        assert!(zone.observes(day("2026-12-14")));
        assert!(!zone.observes(day("2026-12-15")));

        let err = with_zones(
            r#"{"z":{"gatewayHost":"g","clusterIp":"10.0.0.1","observeUntil":"2026-12-15"}}"#,
        )
        .unwrap_err();
        assert!(err.contains("observeUntil"), "{err}");
    }

    #[test]
    fn a_privileged_zone_or_one_with_dns_does_not_steer_dns() {
        let zone = |extra: &str| {
            with_zones(&format!(
                r#"{{"z":{{"gatewayHost":"g","clusterIp":"10.0.0.1","steerDns":true{extra}}}}}"#
            ))
        };
        assert!(zone(r#","sharedGateway":true"#).is_ok());
        assert!(
            zone(r#","privileged":true"#)
                .unwrap_err()
                .contains("steerDns")
        );
        assert!(
            zone(r#","sharedGateway":true,"dns":true"#)
                .unwrap_err()
                .contains("steerDns")
        );
    }

    #[test]
    fn zones_need_the_backend_address_and_the_authz_token() {
        let err =
            parse(&[("SANDBOX_EGRESS_ZONES", SMOKE), ("EGRESS_AUTHZ_TOKEN", "t")]).unwrap_err();
        assert!(err.contains("K8S_BACKEND_SERVICE_IP"), "{err}");
        let err = parse(&[
            ("SANDBOX_EGRESS_ZONES", SMOKE),
            ("K8S_BACKEND_SERVICE_IP", "172.20.0.20"),
        ])
        .unwrap_err();
        assert!(err.contains("EGRESS_AUTHZ_TOKEN"), "{err}");
    }
}
