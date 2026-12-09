//! Sandbox profiles: the one name the Helm chart, the backend and identity
//! grants use for a sandbox's `ServiceAccount` and its egress zone.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::Deserialize;

use crate::egress_zones::EgressZone;

/// One profile: the `ServiceAccount` its sandboxes run as, and its zone.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxProfile {
    pub service_account: String,
    #[serde(default)]
    pub zone: Option<EgressZone>,
    /// The chart gives the account RBAC (`kubernetes.access` other than
    /// `none`), so its pods mount its token.
    #[serde(default)]
    pub kubernetes_access: bool,
    /// `docker`: whether a Workspace on it may ask for a Docker daemon.
    /// Declared only: `dockerAccess` alone still decides.
    #[serde(default)]
    pub docker: Option<DockerAllowance>,
    /// `nodeSelectors`: the node pools a Workspace's `nodeSelector` may pick,
    /// empty meaning any. Declared only: nothing refuses a pick outside it.
    #[serde(default)]
    pub node_selectors: Vec<BTreeMap<String, String>>,
    /// `kubernetes.serviceAccount`: the `serviceAccounts` entry the zone calls
    /// the API server as. Declared only.
    #[serde(default)]
    pub kubernetes_service_account: Option<String>,
    /// `sourceControl`: the only proxies its tasks reach. Left out, a Sealed
    /// profile reaches none and a Trusted one every proxy.
    #[serde(default)]
    pub source_control: Option<Vec<moatless_access::SourceControlProxy>>,
}

impl SandboxProfile {
    /// Its isolation class: `sealed` iff its zone sets `sealed: true`.
    pub fn isolation(&self) -> moatless_access::Isolation {
        if self.zone.as_ref().is_some_and(|z| z.sealed) {
            moatless_access::Isolation::Sealed
        } else {
            moatless_access::Isolation::Trusted
        }
    }
}

/// A profile's `docker` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DockerAllowance {
    Off,
    Allowed,
}

/// The profile a sandbox without a grant takes from its people's role.
///
/// A missing role leaves that role's sandboxes on the deployment default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleDefaults {
    pub admin: Option<String>,
    pub user: Option<String>,
}

impl RoleDefaults {
    /// The profile for a sandbox whose people are all admins (`admin`), else
    /// the `user` one.
    pub fn for_role(&self, admin: bool) -> Option<&str> {
        if admin {
            self.admin.as_deref()
        } else {
            self.user.as_deref()
        }
    }

    /// True iff some role defaults to `profile`.
    pub fn contains(&self, profile: &str) -> bool {
        [&self.admin, &self.user]
            .into_iter()
            .any(|role| role.as_deref() == Some(profile))
    }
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
    /// Env `EGRESS_INGRESS_HOSTS`, comma-separated: DNS names of the ingress
    /// load balancer, whose addresses no forwarded connection reaches.
    pub ingress_hosts: Vec<String>,
}

impl std::fmt::Debug for EgressAuthzConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressAuthzConfig")
            .field("port", &self.port)
            .field("ingress_hosts", &self.ingress_hosts)
            .finish_non_exhaustive()
    }
}

/// The default [`EgressAuthzConfig::port`].
const DEFAULT_AUTHZ_PORT: u16 = 50053;

/// Every profile this deployment defines, its role defaults, and what zone
/// pods need to reach the backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxProfiles {
    profiles: BTreeMap<String, SandboxProfile>,
    role_defaults: RoleDefaults,
    /// The backend Service's `clusterIP`, aliased to its in-cluster name in a
    /// zone pod. Set whenever a zone is defined.
    backend_cluster_ip: Option<IpAddr>,
    /// `KUBERNETES_SERVICE_HOST`, which every pod gets. `None` outside a cluster.
    api_server_ip: Option<IpAddr>,
    /// `None` while no zone is defined.
    authz: Option<EgressAuthzConfig>,
}

impl SandboxProfiles {
    /// Reads `SANDBOX_PROFILES`, `SANDBOX_ROLE_DEFAULTS`, `K8S_BACKEND_SERVICE_IP`,
    /// the `EGRESS_*` settings and `KUBERNETES_SERVICE_HOST` through `env`; blank
    /// is unset. A malformed, inconsistent or missing value is an error.
    pub fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let set = |key: &str| env(key).filter(|value| !value.trim().is_empty());
        let profiles: BTreeMap<String, SandboxProfile> = match set("SANDBOX_PROFILES") {
            None => BTreeMap::new(),
            Some(raw) => {
                serde_json::from_str(&raw).map_err(|e| format!("SANDBOX_PROFILES: {e}"))?
            }
        };
        let role_defaults: RoleDefaults = match set("SANDBOX_ROLE_DEFAULTS") {
            None => RoleDefaults::default(),
            Some(raw) => {
                serde_json::from_str(&raw).map_err(|e| format!("SANDBOX_ROLE_DEFAULTS: {e}"))?
            }
        };
        let mut this = Self {
            profiles,
            role_defaults,
            ..Self::default()
        };
        this.check()?;
        if this.zones().next().is_none() {
            return Ok(this);
        }
        let backend_cluster_ip = set("K8S_BACKEND_SERVICE_IP")
            .ok_or(
                "SANDBOX_PROFILES defines a zone but K8S_BACKEND_SERVICE_IP is not set: a zone \
                 pod without DNS reaches the backend only by that address",
            )?
            .trim()
            .parse()
            .map_err(|e| format!("K8S_BACKEND_SERVICE_IP: {e}"))?;
        let token = set("EGRESS_AUTHZ_TOKEN").ok_or(
            "SANDBOX_PROFILES defines a zone but EGRESS_AUTHZ_TOKEN is not set: the zone \
             gateways authenticate to the backend with it",
        )?;
        let port = match set("EGRESS_AUTHZ_PORT") {
            None => DEFAULT_AUTHZ_PORT,
            Some(raw) => raw
                .trim()
                .parse()
                .map_err(|e| format!("EGRESS_AUTHZ_PORT: {e}"))?,
        };
        this.backend_cluster_ip = Some(backend_cluster_ip);
        this.api_server_ip = set("KUBERNETES_SERVICE_HOST").and_then(|ip| ip.trim().parse().ok());
        let ingress_hosts = set("EGRESS_INGRESS_HOSTS").map_or_default(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        });
        this.authz = Some(EgressAuthzConfig {
            port,
            token,
            ingress_hosts,
        });
        Ok(this)
    }

    fn check(&self) -> Result<(), String> {
        for (name, profile) in &self.profiles {
            // `UNRESOLVED_PROFILE` marks a record label no Sandbox reads.
            if name.trim().is_empty() {
                return Err("SANDBOX_PROFILES: a profile has an empty name".to_string());
            }
            if profile.service_account.trim().is_empty() {
                return Err(format!("SANDBOX_PROFILES: {name} has no serviceAccount"));
            }
            if let Some(zone) = &profile.zone {
                zone.check()
                    .map_err(|e| format!("SANDBOX_PROFILES: {name} {e}"))?;
            }
        }
        for (role, name) in [
            ("admin", &self.role_defaults.admin),
            ("user", &self.role_defaults.user),
        ] {
            let Some(name) = name else { continue };
            match self.profiles.get(name) {
                None => {
                    return Err(format!(
                        "SANDBOX_ROLE_DEFAULTS: {role} names `{name}`, which SANDBOX_PROFILES \
                         does not define"
                    ));
                }
                Some(profile) if profile.zone.as_ref().is_some_and(|z| z.sealed) => {
                    return Err(format!(
                        "SANDBOX_ROLE_DEFAULTS: {role} names `{name}`, whose zone is sealed: \
                         only a grant admits a sealed profile"
                    ));
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// Refuses a route secret whose key `owned` claims, such as a reserved
    /// runtime key or a key a service proxy brokers.
    ///
    /// Separate from [`Self::from_env`] because the key vocabularies live in
    /// crates above this one.
    pub fn check_route_secret_keys(&self, owned: impl Fn(&str) -> bool) -> Result<(), String> {
        for (name, zone) in self.zones() {
            if let Some(secret) = zone.route_secrets.iter().find(|s| owned(&s.key)) {
                return Err(format!(
                    "SANDBOX_PROFILES: {name} route secret {} on {} is a key the platform owns",
                    secret.key, secret.host
                ));
            }
        }
        Ok(())
    }

    /// Refuses a signing route to `bucket`, the uploads bucket: its key scope
    /// is each task's own STS session, which a gateway signing as the zone's
    /// role would widen to every task's snapshot.
    pub fn refuse_signing_bucket(&self, bucket: Option<&str>) -> Result<(), String> {
        let Some(bucket) = bucket.map(str::trim).filter(|b| !b.is_empty()) else {
            return Ok(());
        };
        for (name, zone) in self.zones() {
            if let Some(route) = zone
                .signing_routes
                .iter()
                .find(|route| route.bucket() == Some(bucket))
            {
                return Err(format!(
                    "SANDBOX_PROFILES: {name} signing route `{}` names the uploads bucket \
                     {bucket}, whose keys only each task's own session may sign for",
                    route.host
                ));
            }
        }
        Ok(())
    }

    /// The profile named `name`. Compares untrimmed, like the pod label.
    pub fn get(&self, name: &str) -> Option<&SandboxProfile> {
        self.profiles.get(name)
    }

    /// The zone of the profile named `name`, if it has one.
    pub fn zone(&self, name: &str) -> Option<&EgressZone> {
        self.get(name)?.zone.as_ref()
    }

    /// The Task access a Workspace whose `workspaces` entry names `profile`
    /// gives its tasks. A role default is never sealed, so it reads as open.
    pub fn task_access(&self, profile: Option<&str>) -> moatless_access::TaskAccess {
        moatless_access::TaskAccess::of_profile(profile.and_then(|name| self.facts(name)))
    }

    /// What Task access reads of the profile `name`; `None` when undefined.
    pub fn facts(&self, name: &str) -> Option<moatless_access::Profile<'_>> {
        let (name, profile) = self.profiles.get_key_value(name)?;
        let zone = profile.zone.as_ref();
        Some(moatless_access::Profile {
            name,
            sealed: zone.is_some_and(|z| z.sealed),
            services: zone.is_some_and(|z| z.relay_upstream.is_some()),
            source_control: profile.source_control.as_deref(),
        })
    }

    /// Every profile, by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &SandboxProfile)> {
        self.profiles.iter().map(|(name, p)| (name.as_str(), p))
    }

    /// Every zone, by its profile's name.
    pub fn zones(&self) -> impl Iterator<Item = (&str, &EgressZone)> {
        self.profiles
            .iter()
            .filter_map(|(name, p)| Some((name.as_str(), p.zone.as_ref()?)))
    }

    /// Every profile's `ServiceAccount`: the only accounts a sandbox runs as
    /// besides the deployment default.
    pub fn service_accounts(&self) -> impl Iterator<Item = &str> {
        self.profiles.values().map(|p| p.service_account.as_str())
    }

    /// True iff a profile running as `account` has Kubernetes access.
    pub fn kubernetes_access(&self, account: &str) -> bool {
        self.profiles
            .values()
            .any(|p| p.kubernetes_access && p.service_account == account)
    }

    pub fn role_defaults(&self) -> &RoleDefaults {
        &self.role_defaults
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

    const PROFILES: &str = r#"{
        "nonprod":{"serviceAccount":"moatless-nonprod","zone":{
            "gateway":"gw","gatewayHost":"nonprod-gateway.gw.svc.cluster.local","clusterIp":"172.20.0.52",
            "dns":"gateway"}},
        "obs":{"serviceAccount":"moatless-obs","zone":{
            "gateway":"gw","gatewayHost":"obs-gateway.gw.svc.cluster.local","clusterIp":"172.20.0.50",
            "hostAliases":["logs.eu-north-1.amazonaws.com"],"caConfigMap":"moatless-zone-ca",
            "sealed":true}},
        "reader":{"serviceAccount":"moatless-cluster-reader","kubernetesAccess":true}}"#;

    fn parse(vars: &[(&str, &str)]) -> Result<SandboxProfiles, String> {
        SandboxProfiles::from_env(|key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        })
    }

    fn with(profiles: &str, role_defaults: &str) -> Result<SandboxProfiles, String> {
        parse(&[
            ("SANDBOX_PROFILES", profiles),
            ("SANDBOX_ROLE_DEFAULTS", role_defaults),
            ("K8S_BACKEND_SERVICE_IP", "172.20.0.20"),
            ("EGRESS_AUTHZ_TOKEN", "t0ken"),
            ("KUBERNETES_SERVICE_HOST", "172.20.0.1"),
        ])
    }

    #[test]
    fn profiles_are_read_by_name_with_their_zones_and_accounts() {
        let profiles = with(PROFILES, r#"{"admin":"nonprod","user":"reader"}"#).unwrap();
        assert_eq!(
            profiles.get("reader").unwrap().service_account,
            "moatless-cluster-reader"
        );
        assert!(profiles.zone("reader").is_none());
        assert!(profiles.zone("obs").unwrap().sealed);
        assert_eq!(
            profiles.zones().map(|(n, _)| n).collect::<Vec<_>>(),
            ["nonprod", "obs"]
        );
        assert_eq!(
            profiles.service_accounts().collect::<Vec<_>>(),
            [
                "moatless-nonprod",
                "moatless-obs",
                "moatless-cluster-reader"
            ]
        );
        assert!(profiles.kubernetes_access("moatless-cluster-reader"));
        assert!(!profiles.kubernetes_access("moatless-nonprod"));
        assert_eq!(profiles.role_defaults().for_role(true), Some("nonprod"));
        assert_eq!(profiles.role_defaults().for_role(false), Some("reader"));
        assert!(profiles.role_defaults().contains("reader"));
        assert!(!profiles.role_defaults().contains("obs"));
        assert_eq!(profiles.api_server_ip().unwrap().to_string(), "172.20.0.1");
        let authz = profiles.authz().unwrap();
        assert_eq!(authz.port, 50053);
        assert!(!format!("{authz:?}").contains("t0ken"));
        assert!(authz.ingress_hosts.is_empty());
    }

    #[test]
    fn only_a_sealed_profile_gives_sealed_task_access() {
        let profiles = with(
            r#"{"obs":{"serviceAccount":"o","zone":{"gateway":"gw","gatewayHost":"g",
                "clusterIp":"172.20.0.50","sealed":true,"relayUpstream":"http://g:8081"}},
                "nonprod":{"serviceAccount":"n"}}"#,
            "{}",
        )
        .unwrap();
        let sealed = profiles.task_access(Some("obs"));
        assert!(sealed.is_sealed());
        assert!(moatless_access::decide(&sealed, moatless_access::Operation::ServiceProxy).is_ok());
        assert!(!profiles.task_access(Some("nonprod")).is_sealed());
        assert!(!profiles.task_access(Some("undefined")).is_sealed());
        assert!(!profiles.task_access(None).is_sealed());
        let isolation = |name| profiles.get(name).map(SandboxProfile::isolation);
        assert_eq!(isolation("obs"), Some(moatless_access::Isolation::Sealed));
        assert_eq!(
            isolation("nonprod"),
            Some(moatless_access::Isolation::Trusted)
        );
    }

    #[test]
    fn ingress_hosts_are_a_lowercase_comma_list() {
        let profiles = parse(&[
            ("SANDBOX_PROFILES", PROFILES),
            ("K8S_BACKEND_SERVICE_IP", "172.20.0.20"),
            ("EGRESS_AUTHZ_TOKEN", "t0ken"),
            (
                "EGRESS_INGRESS_HOSTS",
                " Moatless.example.com, ,alb-1.elb.amazonaws.com",
            ),
        ])
        .unwrap();
        assert_eq!(
            profiles.authz().unwrap().ingress_hosts,
            ["moatless.example.com", "alb-1.elb.amazonaws.com"]
        );
    }

    #[test]
    fn a_signing_route_to_the_uploads_bucket_is_refused() {
        let profiles = with(
            r#"{"obs":{"serviceAccount":"s","zone":{"gateway":"gw","gatewayHost":"gw",
                "clusterIp":"172.20.0.50","sealed":true,"signingRoutes":[{
                "host":"uploads.s3.eu-north-1.amazonaws.com","service":"s3","region":"eu-north-1",
                "methods":["GET"],"actions":["s3:GetObject"]}]}}}"#,
            "{}",
        )
        .unwrap();
        let err = profiles.refuse_signing_bucket(Some("uploads")).unwrap_err();
        assert!(err.contains("uploads bucket"), "{err}");
        assert!(profiles.refuse_signing_bucket(Some("other")).is_ok());
        assert!(profiles.refuse_signing_bucket(None).is_ok());
    }

    #[test]
    fn a_route_secret_under_an_owned_key_is_refused() {
        let profiles = with(
            r#"{"team":{"serviceAccount":"t","zone":{
                "gateway":"gw","gatewayHost":"g","clusterIp":"172.20.0.51","caConfigMap":"ca",
                "hostAliases":["api.example.com"],
                "routeSecrets":[{"host":"api.example.com","key":"OWNED","secretRef":{"name":"s","key":"K"}}]}}}"#,
            "{}",
        )
        .unwrap();
        let err = profiles
            .check_route_secret_keys(|key| key == "OWNED")
            .unwrap_err();
        assert!(err.contains("team route secret OWNED"), "{err}");
        assert!(profiles.check_route_secret_keys(|_| false).is_ok());
    }

    #[test]
    fn blank_is_no_profiles_and_no_listener() {
        let profiles = parse(&[("SANDBOX_PROFILES", " ")]).unwrap();
        assert_eq!(profiles, SandboxProfiles::default());
        assert!(profiles.authz().is_none());
    }

    #[test]
    fn profiles_without_zones_need_no_backend_address() {
        let profiles = parse(&[("SANDBOX_PROFILES", r#"{"r":{"serviceAccount":"sa"}}"#)]).unwrap();
        assert!(profiles.authz().is_none());
        assert!(profiles.get("r").is_some());
    }

    #[test]
    fn a_role_default_must_name_a_profile_that_is_not_sealed() {
        let err = with(PROFILES, r#"{"admin":"prod"}"#).unwrap_err();
        assert!(err.contains("`prod`"), "{err}");
        let err = with(PROFILES, r#"{"user":"obs"}"#).unwrap_err();
        assert!(err.contains("sealed"), "{err}");
        assert!(with(PROFILES, r#"{"admins":"reader"}"#).is_err());
    }

    #[test]
    fn a_bad_zone_or_profile_is_refused_with_its_name() {
        let err = with(
            r#"{"z":{"serviceAccount":"sa","zone":{"gateway":"gw","gatewayHost":"g","clusterIp":"10.0.0.1",
                "sealed":true,"dns":"cluster"}}}"#,
            "",
        )
        .unwrap_err();
        assert!(err.contains("SANDBOX_PROFILES: z is sealed"), "{err}");
        assert!(with(r#"{"z":{"serviceAccount":" "}}"#, "").is_err());
        assert!(with(r#"{"z":{"serviceAccount":"sa","networkProfile":"z"}}"#, "").is_err());
        let err = with(r#"{"":{"serviceAccount":"sa"}}"#, "").unwrap_err();
        assert!(err.contains("empty name"), "{err}");
    }

    #[test]
    fn zones_need_the_backend_address_and_the_authz_token() {
        let err =
            parse(&[("SANDBOX_PROFILES", PROFILES), ("EGRESS_AUTHZ_TOKEN", "t")]).unwrap_err();
        assert!(err.contains("K8S_BACKEND_SERVICE_IP"), "{err}");
        let err = parse(&[
            ("SANDBOX_PROFILES", PROFILES),
            ("K8S_BACKEND_SERVICE_IP", "172.20.0.20"),
        ])
        .unwrap_err();
        assert!(err.contains("EGRESS_AUTHZ_TOKEN"), "{err}");
    }
}
