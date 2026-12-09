//! Egress zones: sandbox profiles whose sandboxes reach the outside only
//! through one zone gateway, which authorizes each request with the backend.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::Deserialize;

use crate::proxy_rules::{Rule, RuleSet, RuleSpec};
use crate::secret_ref::SecretRef;
use crate::service_proxies::is_env_name;

/// The token the gateway `name` presents to the backend.
///
/// Hex SHA-256 of `EGRESS_AUTHZ_TOKEN`, a newline and `name`, as the chart's
/// `render-config` derives it. A gateway holds its own token only, so it cannot
/// pass for another gateway.
pub fn gateway_token(secret: &str, name: &str) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    sha2::Sha256::digest(format!("{secret}\n{name}").as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// One sandbox profile's zone (see [`crate::sandbox_profiles::SandboxProfile`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EgressZone {
    /// The name of the gateway that serves the zone, which it sends with each
    /// check. One gateway may serve several zones; the backend admits a pod
    /// only through its own zone's gateway.
    pub gateway: String,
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
    /// A sealed zone's gateway holds credentials, so its pods refuse
    /// `dockerAccess` (the privileged `dind` sidecar could reach node
    /// networking, which breaks the source-IP identity the gateway relies on)
    /// and resolve no names, and only a grant admits them.
    #[serde(default)]
    pub sealed: bool,
    /// Extra sandbox env, such as `AWS_SHARED_CREDENTIALS_FILE` for the
    /// placeholder profiles a signing gateway reads. Only `AWS_*` keys, so a
    /// zone never overrides the pod's own env.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// How the zone's pods resolve names.
    #[serde(default)]
    pub dns: DnsMode,
    /// Host patterns a `CONNECT` tunnel may open (see [`host_matches`]).
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// A tunnel may open any host on [`Self::allowed_ports`], as if every
    /// host matched [`Self::allowed_hosts`]. Refused in a sealed zone.
    #[serde(default)]
    pub allow_any_host: bool,
    /// Ports a `CONNECT` tunnel may open.
    #[serde(default = "default_allowed_ports")]
    pub allowed_ports: Vec<u16>,
    /// `NO_PROXY` for [`Self::proxy_url`]; [`DEFAULT_NO_PROXY`] when unset.
    pub no_proxy: Option<String>,
    /// A forwarded connection outside [`Self::allowed_hosts`] or
    /// [`Self::allowed_ports`] is allowed and logged with the reason it would
    /// be refused, to learn the zone's allowlist. Refused in a sealed zone.
    #[serde(default)]
    pub observe: bool,
    /// The first day [`Self::observe`] no longer applies, so the zone enforces
    /// from that date without a redeploy. Needs `observe`.
    #[serde(default)]
    pub observe_until: Option<chrono::NaiveDate>,
    /// The routes whose requests the gateway signs with the zone's AWS role.
    #[serde(default)]
    pub signing_routes: Vec<SigningRoute>,
    /// The network secrets declared on the zone's routes, one entry per route
    /// and key, as the chart derives them from a route's `secrets`.
    #[serde(default)]
    pub route_secrets: Vec<RouteSecret>,
}

/// A network secret declared on one route: the zone's pods hold a placeholder
/// for [`Self::key`], which the gateway swaps for the value on that route.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteSecret {
    /// The route's host, one lowercase host.
    pub host: String,
    /// The env var the placeholder is set as.
    pub key: String,
    /// The Secret key that holds the value.
    pub secret_ref: SecretRef,
    /// The requests the value is sent with, as [`RuleSet`] matches them with
    /// no caller; empty is any request to [`Self::host`].
    #[serde(default)]
    pub rules: Vec<RuleSpec>,
}

impl RouteSecret {
    /// The parsed [`Self::rules`]; [`EgressZone::check`] has refused a zone
    /// where this fails.
    pub fn rule_set(&self) -> Result<RuleSet, String> {
        let rules = self
            .rules
            .iter()
            .map(|spec| {
                // The route's zone is the caller: a caller limit would read as
                // narrowing a binding no other caller can reach.
                if spec.service_accounts.is_some() || spec.users.is_some() || spec.zones.is_some() {
                    return Err(format!(
                        "rule `{}` names serviceAccounts, users or zones; the route's zone \
                         is its only caller",
                        spec.path
                    ));
                }
                if let Some(method) = spec
                    .methods
                    .iter()
                    .find(|m| m.is_empty() || !m.bytes().all(|b| b.is_ascii_uppercase()))
                {
                    return Err(format!(
                        "rule `{}`: method `{method}` is not an upper-case HTTP method",
                        spec.path
                    ));
                }
                Rule::from_spec(spec)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RuleSet::new(rules))
    }

    fn check(&self) -> Result<(), String> {
        let at = |what: String| format!("route secret {} on {}: {what}", self.key, self.host);
        if !is_host_pattern(&self.host) || self.host.starts_with('.') {
            return Err(at("the host is not one lowercase host".to_string()));
        }
        if !is_env_name(&self.key) {
            return Err(at("the key is not an env var name".to_string()));
        }
        self.secret_ref.check().map_err(at)?;
        self.rule_set().map(drop).map_err(at)
    }
}

/// A route the gateway re-signs with AWS `SigV4`, as the chart derives it from
/// a route with `awsSigning`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SigningRoute {
    /// One host: for S3, one bucket's virtual-hosted name.
    pub host: String,
    /// The `SigV4` service name, such as `s3` or `logs`.
    pub service: String,
    pub region: String,
    /// The upper-case methods the route admits.
    pub methods: Vec<String>,
    /// The IAM actions the zone's role may take through the route, such as
    /// `logs:FilterLogEvents`.
    pub actions: Vec<String>,
}

impl SigningRoute {
    /// Refuses a route that could sign for more than one bucket or service
    /// call it names.
    fn check(&self) -> Result<(), String> {
        let host = &self.host;
        if !is_host_pattern(host) || host.starts_with('.') {
            return Err(format!(
                "signing route `{host}` is not one lowercase host: a wildcard signs for every \
                 host under it"
            ));
        }
        // `s3.<region>`, `s3-<region>` and `s3.amazonaws.com` reach any
        // account's bucket by path, so the signature would hold for all.
        if host.starts_with("s3.") || host.starts_with("s3-") {
            return Err(format!(
                "signing route `{host}` is a regional S3 host, which reaches every account's \
                 buckets: name one bucket's host, `<bucket>.s3.{}.amazonaws.com`",
                self.region
            ));
        }
        if self.service == "s3" && bucket_of(host).is_none() {
            return Err(format!(
                "signing route `{host}` signs for S3 but is not `<bucket>.s3.{}.amazonaws.com`",
                self.region
            ));
        }
        if self.methods.is_empty() {
            return Err(format!("signing route `{host}` names no methods"));
        }
        if let Some(method) = self
            .methods
            .iter()
            .find(|m| m.is_empty() || !m.bytes().all(|b| b.is_ascii_uppercase()))
        {
            return Err(format!(
                "signing route `{host}` method `{method}` is not an upper-case HTTP method"
            ));
        }
        if self.actions.is_empty() {
            return Err(format!(
                "signing route `{host}` names no actions: the IAM actions the zone's role may \
                 take through it"
            ));
        }
        if let Some(action) = self.actions.iter().find(|a| !is_iam_action(a)) {
            return Err(format!(
                "signing route `{host}` action `{action}` is not one `service:Action`"
            ));
        }
        Ok(())
    }

    /// The bucket this route names, if it is an S3 bucket host.
    pub fn bucket(&self) -> Option<&str> {
        bucket_of(&self.host)
    }
}

/// The bucket of a virtual-hosted S3 name, `<bucket>.s3.<region>.amazonaws.com`
/// or `<bucket>.s3.amazonaws.com`.
fn bucket_of(host: &str) -> Option<&str> {
    let (bucket, rest) = host.split_once(".s3.")?;
    let region_ok = rest == "amazonaws.com"
        || rest
            .strip_suffix(".amazonaws.com")
            .is_some_and(|region| !region.is_empty() && !region.contains('.'));
    (!bucket.is_empty() && !bucket.contains('.') && region_ok).then_some(bucket)
}

/// True iff `action` is `service:Action`, where only the action part may end
/// in a `*`, and never the whole of it.
fn is_iam_action(action: &str) -> bool {
    let Some((service, name)) = action.split_once(':') else {
        return false;
    };
    let name = name.strip_suffix('*').unwrap_or(name);
    !service.is_empty()
        && service
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// How a zone's pods resolve names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DnsMode {
    /// The cluster DNS, which resolves around the gateway.
    Cluster,
    /// The zone gateway's resolver, which answers every outside name with
    /// [`EgressZone::cluster_ip`], so a tool that ignores `HTTPS_PROXY` still
    /// reaches the gateway. It forwards reverse lookups out of the cluster.
    Gateway,
    /// No resolver: the pod reaches the gateway, the backend and the API
    /// server by `/etc/hosts` aliases only.
    #[default]
    None,
}

/// The `NO_PROXY` a zone's proxy env carries unless the zone sets its own:
/// localhost, the cluster domain, RFC 1918, the link-local metadata IP and the
/// EKS Pod Identity agent.
pub const DEFAULT_NO_PROXY: &str = "localhost,127.0.0.1,::1,.svc,.svc.cluster.local,\
    .cluster.local,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.169.254,169.254.170.23,\
    kubernetes.default";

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

    /// True iff a `CONNECT` tunnel may open `host`: [`Self::allow_any_host`], or a
    /// match in [`Self::allowed_hosts`].
    pub fn allows_host(&self, host: &str) -> bool {
        self.allow_any_host
            || self
                .allowed_hosts
                .iter()
                .any(|pattern| host_matches(pattern, host))
    }

    /// The route secrets that answer `key`, one per route it is declared on.
    pub fn route_secrets_for<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a RouteSecret> {
        self.route_secrets.iter().filter(move |s| s.key == key)
    }

    /// Refuses a route secret the gateway could never swap, or one key that
    /// two routes would give two values.
    fn check_route_secrets(&self) -> Result<(), String> {
        for secret in &self.route_secrets {
            secret.check()?;
            // A secret on a host the gateway passes through by SNI reaches the
            // upstream as its literal placeholder.
            if !self.host_aliases.contains(&secret.host) {
                return Err(format!(
                    "route secret {} names {}, which is not one of the zone's routes",
                    secret.key, secret.host
                ));
            }
            if self
                .route_secrets_for(&secret.key)
                .filter(|other| other.host == secret.host)
                .count()
                > 1
            {
                return Err(format!(
                    "route secret {} is declared twice on {}: one entry holds its rules",
                    secret.key, secret.host
                ));
            }
            if let Some(other) = self
                .route_secrets_for(&secret.key)
                .find(|other| other.secret_ref != secret.secret_ref)
            {
                return Err(format!(
                    "route secret {} has two secretRefs, on {} and {}: one placeholder \
                     cannot stand for two values",
                    secret.key, secret.host, other.host
                ));
            }
        }
        Ok(())
    }

    /// Refuses a zone whose settings contradict each other.
    pub(crate) fn check(&self) -> Result<(), String> {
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
        if self.sealed && self.dns != DnsMode::None {
            return Err(
                "is sealed, so its dns must be none: a resolver is a channel out that \
                 bypasses the gateway"
                    .to_string(),
            );
        }
        if self.sealed && self.proxy_url.is_some() {
            return Err(
                "is sealed, so it refuses proxyUrl: a tunnel is a channel out around its routes"
                    .to_string(),
            );
        }
        if self.allow_any_host && self.sealed {
            return Err(
                "is sealed, so it refuses allowAnyHost: a sealed zone reaches only its routes"
                    .to_string(),
            );
        }
        if self.observe && self.sealed {
            return Err("is sealed, so it refuses observe".to_string());
        }
        if self.observe_until.is_some() && !self.observe {
            return Err("sets observeUntil, which needs observe".to_string());
        }
        for route in &self.signing_routes {
            route.check()?;
        }
        self.check_route_secrets()?;
        if let Some(pattern) = self.allowed_hosts.iter().find(|p| !is_host_pattern(p)) {
            return Err(format!(
                "allowedHosts entry `{pattern}` is not a lowercase host or .suffix"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(json: &str) -> Result<EgressZone, String> {
        let zone: EgressZone = serde_json::from_str(json).map_err(|e| e.to_string())?;
        zone.check()?;
        Ok(zone)
    }

    /// `{"gateway":"g","gatewayHost":"g","clusterIp":"10.0.0.1"` plus `extra`.
    fn with(extra: &str) -> Result<EgressZone, String> {
        zone(&format!(
            r#"{{"gateway":"g","gatewayHost":"g","clusterIp":"10.0.0.1"{extra}}}"#
        ))
    }

    #[test]
    fn a_malformed_or_incomplete_zone_is_refused() {
        assert!(zone(r#"{"gatewayHost":"g"}"#).is_err());
        assert!(zone(r#"{"gatewayHost":"g","clusterIp":"nope"}"#).is_err());
        assert!(with(r#","tls":true"#).is_err());
        assert!(with(r#","steerDns":true"#).is_err());
        assert!(with(r#","privileged":true"#).is_err());
        assert!(with(r#","dns":true"#).is_err());
        let no_ca = with(r#","hostAliases":["a"]"#).unwrap_err();
        assert!(no_ca.contains("caConfigMap"), "{no_ca}");
    }

    #[test]
    fn dns_defaults_to_none_and_reads_each_mode() {
        assert_eq!(with("").unwrap().dns, DnsMode::None);
        assert_eq!(with(r#","dns":"cluster""#).unwrap().dns, DnsMode::Cluster);
        assert_eq!(with(r#","dns":"gateway""#).unwrap().dns, DnsMode::Gateway);
        assert!(with(r#","dns":"steer""#).is_err());
    }

    #[test]
    fn a_zone_env_takes_aws_keys_only() {
        let env = |env: &str| with(&format!(r#","env":{env}"#));
        assert_eq!(
            env(r#"{"AWS_REGION":"eu-north-1"}"#).unwrap().env["AWS_REGION"],
            "eu-north-1"
        );
        assert!(
            env(r#"{"HTTPS_PROXY":"x"}"#)
                .unwrap_err()
                .contains("HTTPS_PROXY")
        );
        assert!(env(r#"{"AWS_":"x"}"#).is_err());
    }

    #[test]
    fn a_gateway_url_must_name_the_gateway() {
        let url = |key: &str, url: &str| {
            zone(&format!(
                r#"{{"gateway":"gw","gatewayHost":"gw.ns.svc.cluster.local","clusterIp":"10.0.0.1","{key}":"{url}"}}"#
            ))
        };
        assert!(url("relayUpstream", "http://gw.ns.svc.cluster.local:8080").is_ok());
        assert!(url("proxyUrl", "http://10.0.0.1:3128").is_ok());
        let err = url("relayUpstream", "http://gw:8080").unwrap_err();
        assert!(err.contains("relayUpstream"), "{err}");
        assert!(url("proxyUrl", "http://squid:3128").is_err());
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
        let zone = zone(
            r#"{"gateway":"shared","gatewayHost":"gw","clusterIp":"10.0.0.1",
                "proxyUrl":"http://gw:3128","dns":"cluster","allowedHosts":[".github.com"]}"#,
        )
        .unwrap();
        assert_eq!(zone.gateway, "shared");
        assert_eq!(zone.dns, DnsMode::Cluster);
        assert_eq!(zone.allowed_ports, [443]);
        assert_eq!(zone.no_proxy(), DEFAULT_NO_PROXY);
        assert!(zone.no_proxy().contains("169.254.170.23"));
        assert!(zone.allows_host("api.github.com"));
        assert!(!zone.allows_host("example.com"));
    }

    #[test]
    fn a_sealed_zone_refuses_dns_a_proxy_and_observe() {
        let sealed = |extra: &str| with(&format!(r#","sealed":true{extra}"#));
        assert!(sealed("").is_ok());
        assert!(sealed(r#","dns":"none""#).is_ok());
        for (extra, word) in [
            (r#","dns":"cluster""#, "dns"),
            (r#","dns":"gateway""#, "dns"),
            (r#","proxyUrl":"http://g:3128""#, "proxyUrl"),
            (r#","observe":true"#, "observe"),
            (r#","allowAnyHost":true"#, "allowAnyHost"),
            (r#","allowedHosts":["Example.com"]"#, "Example.com"),
        ] {
            let err = sealed(extra).unwrap_err();
            assert!(err.contains(word), "{extra}: {err}");
        }
    }

    #[test]
    fn a_zone_that_allows_any_host_still_keeps_its_ports() {
        let zone = with(r#","allowAnyHost":true,"allowedHosts":["pypi.org"]"#).unwrap();
        assert!(zone.allows_host("example.com"));
        assert!(zone.allows_host("pypi.org"));
        assert_eq!(zone.allowed_ports, [443]);
        assert!(!with("").unwrap().allows_host("example.com"));
    }

    #[test]
    fn a_zone_with_a_tunnel_may_also_have_routes_and_a_relay() {
        assert!(
            with(
                r#","proxyUrl":"http://g:3128","hostAliases":["api.example.com"],
                "caConfigMap":"ca","relayUpstream":"http://g:8080""#
            )
            .is_ok()
        );
        let err = zone(r#"{"gatewayHost":"g","clusterIp":"10.0.0.1"}"#).unwrap_err();
        assert!(err.contains("gateway"), "{err}");
    }

    /// The chart's `render-config` runs `printf '%s\n%s' "$EGRESS_AUTHZ_TOKEN"
    /// "$GATEWAY_NAME" | sha256sum`; this is its output for `s3cret` and `shared`.
    #[test]
    fn a_gateway_token_is_the_chart_derivation() {
        assert_eq!(
            super::gateway_token("s3cret", "shared"),
            "a773760a52108f29ba8224f597e635867a9f4c5cbc680e25a5308a374e7ccb0e"
        );
        assert_ne!(
            super::gateway_token("s3cret", "smoke"),
            super::gateway_token("s3cret", "shared")
        );
    }

    /// A zone with one signing route, `route` written over the defaults.
    fn signing(route: &str) -> Result<EgressZone, String> {
        with(&format!(
            r#","signingRoutes":[{{"service":"s3","region":"eu-north-1","methods":["GET"],
                "actions":["s3:GetObject"],{route}}}]"#
        ))
    }

    #[test]
    fn a_signing_route_names_one_bucket() {
        let zone = signing(r#""host":"logs.s3.eu-north-1.amazonaws.com""#).unwrap();
        assert_eq!(zone.signing_routes[0].bucket(), Some("logs"));
        for (host, word) in [
            ("s3.eu-north-1.amazonaws.com", "regional S3 host"),
            ("s3.amazonaws.com", "regional S3 host"),
            ("s3-eu-north-1.amazonaws.com", "regional S3 host"),
            (".s3.eu-north-1.amazonaws.com", "wildcard"),
            ("*.s3.eu-north-1.amazonaws.com", "wildcard"),
            ("a.b.s3.eu-north-1.amazonaws.com", "<bucket>"),
            ("logs.eu-north-1.amazonaws.com", "<bucket>"),
        ] {
            let err = signing(&format!(r#""host":"{host}""#)).unwrap_err();
            assert!(err.contains(word), "{host}: {err}");
        }
    }

    #[test]
    fn a_signing_route_names_its_methods_and_actions() {
        let route = |methods: &str, actions: &str| {
            with(&format!(
                r#","signingRoutes":[{{"host":"logs.eu-north-1.amazonaws.com","service":"logs",
                    "region":"eu-north-1","methods":{methods},"actions":{actions}}}]"#
            ))
        };
        assert!(
            route(
                r#"["POST"]"#,
                r#"["logs:FilterLogEvents","logs:Describe*"]"#
            )
            .is_ok()
        );
        for (methods, actions, word) in [
            ("[]", r#"["logs:GetLogEvents"]"#, "no methods"),
            (r#"["post"]"#, r#"["logs:GetLogEvents"]"#, "post"),
            (r#"["POST"]"#, "[]", "no actions"),
            (r#"["POST"]"#, r#"["*"]"#, "`*`"),
            (r#"["POST"]"#, r#"["logs:*"]"#, "logs:*"),
            (r#"["POST"]"#, r#"["GetLogEvents"]"#, "GetLogEvents"),
        ] {
            let err = route(methods, actions).unwrap_err();
            assert!(err.contains(word), "{methods} {actions}: {err}");
        }
        assert!(
            with(r#","signingRoutes":[{"host":"logs.eu-north-1.amazonaws.com","service":"logs","region":"eu-north-1","methods":["POST"]}]"#)
                .is_err()
        );
    }

    #[test]
    fn observe_until_ends_observing_on_its_date() {
        let zone = with(r#","observe":true,"observeUntil":"2026-12-15""#).unwrap();
        let day = |d: &str| d.parse::<chrono::NaiveDate>().unwrap();
        assert!(zone.observes(day("2026-12-14")));
        assert!(!zone.observes(day("2026-12-15")));

        let err = with(r#","observeUntil":"2026-12-15""#).unwrap_err();
        assert!(err.contains("observeUntil"), "{err}");
    }
    /// A zone that routes `api.example.com`, plus `secrets` as its route secrets.
    fn with_route_secrets(secrets: &str) -> Result<EgressZone, String> {
        with(&format!(
            r#","hostAliases":["api.example.com"],"caConfigMap":"ca","routeSecrets":{secrets}"#
        ))
    }

    #[test]
    fn a_route_secret_on_a_route_parses_and_is_found_by_key() {
        let zone = with_route_secrets(
            r#"[{"host":"api.example.com","key":"LIVE_KEY","secretRef":{"name":"s","key":"LIVE"}},
                {"host":"api.example.com","key":"TEST_KEY","secretRef":{"name":"s","key":"TEST"},"rules":[{"methods":["GET"],"path":"/v1/**"}]}]"#,
        )
        .unwrap();
        assert_eq!(zone.route_secrets_for("TEST_KEY").count(), 1);
        assert_eq!(zone.route_secrets_for("NONE").count(), 0);
    }

    #[test]
    fn a_route_secret_off_the_zones_routes_is_refused() {
        let err = with_route_secrets(
            r#"[{"host":"other.example.com","key":"K","secretRef":{"name":"s","key":"K"}}]"#,
        )
        .unwrap_err();
        assert!(err.contains("not one of the zone's routes"), "{err}");
    }

    #[test]
    fn one_key_with_two_secret_refs_is_refused() {
        let err = zone(
            r#"{"gateway":"g","gatewayHost":"g","clusterIp":"10.0.0.1","caConfigMap":"ca",
                "hostAliases":["a.example.com","b.example.com"],
                "routeSecrets":[{"host":"a.example.com","key":"K","secretRef":{"name":"s","key":"A"}},
                                {"host":"b.example.com","key":"K","secretRef":{"name":"s","key":"B"}}]}"#,
        )
        .unwrap_err();
        assert!(err.contains("two secretRefs"), "{err}");
    }

    #[test]
    fn one_key_declared_twice_on_one_host_is_refused() {
        let err = with_route_secrets(
            r#"[{"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},"rules":[{"methods":["GET"],"path":"/**"}]},
                {"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},"rules":[{"methods":["POST"],"path":"/**"}]}]"#,
        )
        .unwrap_err();
        assert!(err.contains("declared twice"), "{err}");
    }

    #[test]
    fn a_malformed_route_secret_is_refused() {
        for (secret, expected) in [
            (
                r#"{"host":"api.example.com","key":"lower","secretRef":{"name":"s","key":"K"}}"#,
                "env var name",
            ),
            (
                r#"{"host":"api.example.com","key":"K","secretRef":{"name":"..","key":"K"}}"#,
                "secretRef name",
            ),
            (
                r#"{"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},"rules":[{"methods":["get"],"path":"/v1"}]}"#,
                "upper-case",
            ),
            (
                r#"{"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},"rules":[{"methods":[],"path":"/v1"}]}"#,
                "no method",
            ),
            (
                r#"{"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},"rules":[{"methods":["GET"],"path":"v1"}]}"#,
                "v1",
            ),
            (
                r#"{"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},"methods":["GET"]}"#,
                "unknown field",
            ),
            (
                r#"{"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},"paths":["/v1"]}"#,
                "unknown field",
            ),
        ] {
            let err = with_route_secrets(&format!("[{secret}]")).unwrap_err();
            assert!(err.contains(expected), "{expected}: {err}");
        }
    }

    #[test]
    fn a_route_secret_rule_with_a_caller_limit_is_refused() {
        for limit in [
            r#""serviceAccounts":["sa"]"#,
            r#""users":["u"]"#,
            r#""zones":["z"]"#,
        ] {
            let err = with_route_secrets(&format!(
                r#"[{{"host":"api.example.com","key":"K","secretRef":{{"name":"s","key":"K"}},
                    "rules":[{{"methods":["GET"],"path":"/v1",{limit}}}]}}]"#
            ))
            .unwrap_err();
            assert!(err.contains("only caller"), "{limit}: {err}");
        }
    }

    #[test]
    fn a_route_secret_takes_body_and_query_rules() {
        let zone = with_route_secrets(
            r#"[{"host":"api.example.com","key":"K","secretRef":{"name":"s","key":"K"},
                "rules":[{"methods":["POST"],"path":"/api/ds/query",
                          "body":{"pointer":"/queries/*/datasource/uid","oneOf":["prometheus"]}},
                         {"methods":["GET"],"path":"/api/search","query":{"param":"type","oneOf":["dash-db"]}}]}]"#,
        )
        .unwrap();
        let secret = zone.route_secrets_for("K").next().unwrap();
        assert_eq!(secret.rules.len(), 2);
        assert!(secret.rule_set().is_ok());
    }
}
