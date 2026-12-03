//! The privileged sandbox settings an administrator assigns to one
//! repository's one git-declared Workspace.

use std::collections::{BTreeMap, HashMap};

use serde::Deserialize;

use crate::egress_zones::is_host_pattern;
use crate::sandbox_profiles::SandboxProfiles;

/// One Workspace's grant: the value of each admin-only field, which git sync
/// assigns whether or not its `.moatless/workspaces.json` entry declares it,
/// and the user it is private to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceIdentityGrant {
    /// The declaring repository as `owner/name`, compared case-insensitively.
    pub repository: String,
    /// The entry's `source_key`, `default` for the repository's own Workspace.
    pub workspace: String,
    /// The sandbox profile the Workspace's sandboxes run as. Without one they
    /// take their people's role default.
    pub profile: Option<String>,
    pub node_selector: Option<BTreeMap<String, String>>,
    /// Makes the Workspace user-scoped to this user rather than inheriting the
    /// repository's scope. Never read from git: a privileged identity would
    /// otherwise reach every user of a global repository.
    pub owner_user_id: Option<String>,
    /// The `availability: granted` service proxies the Workspace may use once
    /// its `workspaces.json` entry lists them too.
    #[serde(default)]
    pub services: Vec<String>,
    /// What the GitHub and git proxies let the Workspace write beyond its
    /// placed repositories' pull requests and feature branches.
    #[serde(default)]
    pub github_policy: Option<GitHubPolicyGrant>,
    /// Host patterns a `CONNECT` tunnel from the zone of [`Self::profile`] may
    /// open besides the zone's own `allowedHosts`.
    #[serde(default)]
    pub egress_hosts: Vec<String>,
}

/// A write the GitHub and git proxies refuse unless a grant names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GitHubCapability {
    /// A review whose event is `APPROVE`.
    Approve,
    /// Merging a pull request.
    Merge,
    /// Pushing a ref under `refs/tags/`.
    PushTags,
    /// Pushing the default branch, `main` or `master`.
    PushDefaultBranch,
}

impl GitHubCapability {
    /// The name a grant spells it with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Merge => "merge",
            Self::PushTags => "pushTags",
            Self::PushDefaultBranch => "pushDefaultBranch",
        }
    }
}

/// A grant's `githubPolicy`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitHubPolicyGrant {
    #[serde(default)]
    pub capabilities: Vec<GitHubCapability>,
    /// github.com repositories as `owner/name` the Workspace may write to
    /// without placing them.
    #[serde(default)]
    pub extra_repos: Vec<String>,
}

/// What the GitHub and git proxies allow in every Workspace, beside its grant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitHubPolicyDefaults {
    /// `GITHUB_PROXY_POLICY_ORGS`: `host/owner` pairs, lowercased, whose
    /// repositories every Workspace may push branches to and open pull
    /// requests in, as if it placed them.
    pub orgs: Vec<String>,
    /// `GITHUB_PROXY_POLICY_RUN_AS`: the capabilities a request made as a
    /// run-as user holds in every Workspace, keyed by user id.
    pub run_as: HashMap<String, Vec<GitHubCapability>>,
}

impl GitHubPolicyDefaults {
    /// Builds the defaults from the two env values; blank reads as unset.
    pub fn parse(orgs: Option<&str>, run_as: Option<&str>) -> Result<Self, String> {
        let orgs = orgs
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|org| !org.is_empty())
            .map(|org| {
                org.split_once('/')
                    .filter(|(host, owner)| host.contains('.') && valid_slug_part(owner))
                    .map(|_| org.to_ascii_lowercase())
                    .ok_or_else(|| format!("GITHUB_PROXY_POLICY_ORGS: `{org}` is not `host/owner`"))
            })
            .collect::<Result<_, _>>()?;
        let run_as = match run_as.filter(|json| !json.trim().is_empty()) {
            Some(json) => serde_json::from_str(json)
                .map_err(|e| format!("GITHUB_PROXY_POLICY_RUN_AS: {e}"))?,
            None => HashMap::new(),
        };
        Ok(Self { orgs, run_as })
    }

    /// The capabilities `user` holds in every Workspace.
    pub fn run_as_capabilities(&self, user: &str) -> &[GitHubCapability] {
        self.run_as.get(user).map_or(&[], Vec::as_slice)
    }
}

/// Whether `part` is a valid owner or repository name.
fn valid_slug_part(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Every grant this deployment makes, read from `WORKSPACE_IDENTITY_GRANTS`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceIdentityGrants(Vec<WorkspaceIdentityGrant>);

impl WorkspaceIdentityGrants {
    pub fn new(grants: Vec<WorkspaceIdentityGrant>) -> Self {
        Self(grants)
    }

    /// Parses the JSON array `WORKSPACE_IDENTITY_GRANTS` holds.
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json).map(Self)
    }

    /// Refuses a grant naming a profile `profiles` does not define, and
    /// `egressHosts` outside a zone or not written as host patterns, so a typo
    /// fails startup rather than a sandbox start.
    pub fn check(&self, profiles: &SandboxProfiles) -> Result<(), String> {
        for grant in &self.0 {
            let at = format!("{}/{}", grant.repository, grant.workspace);
            if let Some(profile) = &grant.profile
                && profiles.get(profile).is_none()
            {
                return Err(format!(
                    "{at}: profile `{profile}` is not defined by SANDBOX_PROFILES"
                ));
            }
            if grant.egress_hosts.is_empty() {
                continue;
            }
            if grant
                .profile
                .as_deref()
                .is_none_or(|profile| profiles.zone(profile).is_none())
            {
                return Err(format!(
                    "{at}: egressHosts needs a profile with an egress zone"
                ));
            }
            if let Some(host) = grant.egress_hosts.iter().find(|h| !is_host_pattern(h)) {
                return Err(format!(
                    "{at}: egressHosts entry `{host}` is not a lowercase host or .suffix"
                ));
            }
        }
        Ok(())
    }

    /// Refuses an `extraRepos` entry that is not `owner/name`.
    pub fn check_github_policy(&self) -> Result<(), String> {
        for grant in &self.0 {
            let Some(policy) = &grant.github_policy else {
                continue;
            };
            if let Some(slug) = policy.extra_repos.iter().find(|slug| {
                !slug
                    .split_once('/')
                    .is_some_and(|(owner, name)| valid_slug_part(owner) && valid_slug_part(name))
            }) {
                return Err(format!(
                    "{}/{}: githubPolicy.extraRepos names `{slug}`, which is not `owner/name`",
                    grant.repository, grant.workspace
                ));
            }
        }
        Ok(())
    }

    /// Refuses a grant naming a service `defined` does not hold.
    pub fn check_services(&self, defined: impl Fn(&str) -> bool) -> Result<(), String> {
        for grant in &self.0 {
            if let Some(service) = grant.services.iter().find(|s| !defined(s)) {
                return Err(format!(
                    "{}/{}: services names `{service}`, which SERVICE_PROXIES_JSON does not define",
                    grant.repository, grant.workspace
                ));
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The grant for `workspace` in the repository `owner/name`, if any.
    pub fn find(&self, repository: &str, workspace: &str) -> Option<&WorkspaceIdentityGrant> {
        self.0
            .iter()
            .find(|g| g.repository.eq_ignore_ascii_case(repository) && g.workspace == workspace)
    }
}

/// The org sync and identity grant settings.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceSyncConfig {
    /// `GITHUB_ORG_SYNC_ORGS`: the organizations (or users) whose
    /// repositories are registered as global repositories, each a bare GitHub
    /// owner or `<provider>:<host>/<owner>`. Empty disables the org sync.
    pub github_orgs: Vec<String>,
    /// `GITHUB_ORG_SYNC_USER_ID`: the user whose GitHub credential lists the
    /// organizations, recorded as the creator of each repository it registers.
    pub github_org_sync_user_id: Option<String>,
    /// `WORKSPACE_IDENTITY_GRANTS`, a JSON array.
    pub identity_grants: WorkspaceIdentityGrants,
}

impl WorkspaceSyncConfig {
    /// Builds the settings from the three env values; blank reads as unset.
    pub fn parse(
        github_orgs: Vec<String>,
        github_org_sync_user_id: Option<String>,
        identity_grants: Option<String>,
    ) -> Result<Self, String> {
        let identity_grants = match identity_grants.filter(|json| !json.trim().is_empty()) {
            Some(json) => WorkspaceIdentityGrants::parse(&json)
                .map_err(|e| format!("WORKSPACE_IDENTITY_GRANTS: {e}"))?,
            None => WorkspaceIdentityGrants::default(),
        };
        let github_org_sync_user_id = github_org_sync_user_id.filter(|id| !id.trim().is_empty());
        if !github_orgs.is_empty() && github_org_sync_user_id.is_none() {
            return Err(
                "GITHUB_ORG_SYNC_ORGS is set but GITHUB_ORG_SYNC_USER_ID is not".to_string(),
            );
        }
        Ok(Self {
            github_orgs,
            github_org_sync_user_id,
            identity_grants,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_defaults_parse_orgs_and_run_as_capabilities() {
        let defaults = GitHubPolicyDefaults::parse(
            Some(" github.com/Soaplabs , git.moatless.xyz/config-dev,"),
            Some(r#"{"bot":["approve","merge"]}"#),
        )
        .unwrap();
        assert_eq!(
            defaults.orgs,
            ["github.com/soaplabs", "git.moatless.xyz/config-dev"]
        );
        assert_eq!(
            defaults.run_as_capabilities("bot"),
            [GitHubCapability::Approve, GitHubCapability::Merge]
        );
        assert!(defaults.run_as_capabilities("someone").is_empty());
        assert_eq!(
            GitHubPolicyDefaults::parse(None, Some(" ")).unwrap(),
            GitHubPolicyDefaults::default()
        );
    }

    #[test]
    fn policy_defaults_refuse_an_org_without_a_host_or_an_unknown_capability() {
        for orgs in [
            "soaplabs",
            "github.com/",
            "github.com/a/b",
            "localhost/soaplabs",
        ] {
            assert!(
                GitHubPolicyDefaults::parse(Some(orgs), None).is_err(),
                "{orgs}"
            );
        }
        assert!(GitHubPolicyDefaults::parse(None, Some(r#"{"bot":["admin"]}"#)).is_err());
    }

    #[test]
    fn a_grant_is_found_by_repository_case_insensitively_and_by_exact_key() {
        let grants = WorkspaceIdentityGrants::parse(
            r#"[{"repository":"Soaplabs/soap-agent-ops","workspace":"admin",
                 "profile":"nonprod",
                 "nodeSelector":{"workload":"moatless-od"},"ownerUserId":"u1"}]"#,
        )
        .unwrap();

        let grant = grants.find("soaplabs/soap-agent-ops", "admin").unwrap();
        assert_eq!(grant.profile.as_deref(), Some("nonprod"));
        assert_eq!(grant.owner_user_id.as_deref(), Some("u1"));
        assert!(grants.find("soaplabs/soap-agent-ops", "Admin").is_none());
        assert!(grants.find("soaplabs/soap-specs", "admin").is_none());
    }

    #[test]
    fn a_grant_naming_an_undefined_service_is_refused() {
        let grants = WorkspaceIdentityGrants::parse(
            r#"[{"repository":"a/b","workspace":"default","services":["grafana","jira"]}]"#,
        )
        .unwrap();
        let err = grants.check_services(|s| s == "grafana").unwrap_err();
        assert!(err.contains("`jira`"), "{err}");
        assert!(grants.check_services(|_| true).is_ok());
    }

    #[test]
    fn a_github_policy_is_read_and_a_malformed_extra_repo_refused() {
        let grants = WorkspaceIdentityGrants::parse(
            r#"[{"repository":"a/b","workspace":"global","githubPolicy":
                {"capabilities":["approve","pushDefaultBranch"],"extraRepos":["soaplabs/ci"]}}]"#,
        )
        .unwrap();
        let policy = grants
            .find("a/b", "global")
            .unwrap()
            .github_policy
            .clone()
            .unwrap();
        assert_eq!(
            policy.capabilities,
            [
                GitHubCapability::Approve,
                GitHubCapability::PushDefaultBranch
            ]
        );
        assert!(grants.check_github_policy().is_ok());

        let bad = WorkspaceIdentityGrants::parse(
            r#"[{"repository":"a/b","workspace":"global","githubPolicy":{"extraRepos":["ci"]}}]"#,
        )
        .unwrap();
        assert!(bad.check_github_policy().unwrap_err().contains("`ci`"));
        assert!(
            WorkspaceIdentityGrants::parse(
                r#"[{"repository":"a/b","workspace":"g","githubPolicy":{"capabilities":["admin"]}}]"#
            )
            .is_err()
        );
    }

    fn profiles() -> SandboxProfiles {
        SandboxProfiles::from_env(|key| {
            match key {
                "SANDBOX_PROFILES" => Some(
                    r#"{"smoke":{"serviceAccount":"moatless-smoke",
                        "zone":{"gateway":"gw","gatewayHost":"g","clusterIp":"172.20.200.10"}},
                        "cluster-reader":{"serviceAccount":"moatless-cluster-reader"}}"#,
                ),
                "K8S_BACKEND_SERVICE_IP" => Some("172.20.0.20"),
                "EGRESS_AUTHZ_TOKEN" => Some("t"),
                _ => None,
            }
            .map(str::to_string)
        })
        .unwrap()
    }

    #[test]
    fn a_grant_naming_an_undefined_profile_is_refused() {
        let grants = WorkspaceIdentityGrants::parse(
            r#"[{"repository":"a/b","workspace":"default","profile":"cluster-raeder"}]"#,
        )
        .unwrap();
        let err = grants.check(&profiles()).unwrap_err();
        assert!(
            err.starts_with("a/b/default: profile `cluster-raeder`"),
            "{err}"
        );
        let ok = WorkspaceIdentityGrants::parse(
            r#"[{"repository":"a/b","workspace":"default","profile":"cluster-reader"}]"#,
        )
        .unwrap();
        assert!(ok.check(&profiles()).is_ok());
    }

    #[test]
    fn egress_hosts_need_a_profile_with_a_zone() {
        let grants = |json: &str| WorkspaceIdentityGrants::parse(json).unwrap();
        let hosts = grants(
            r#"[{"repository":"a/b","workspace":"s","profile":"smoke",
                 "egressHosts":[".example.com"]}]"#,
        );
        assert!(hosts.check(&profiles()).is_ok());
        let outside = grants(
            r#"[{"repository":"a/b","workspace":"s","profile":"cluster-reader",
                 "egressHosts":["example.com"]}]"#,
        );
        let err = outside.check(&profiles()).unwrap_err();
        assert!(err.contains("with an egress zone"), "{err}");
        let malformed = grants(
            r#"[{"repository":"a/b","workspace":"s","profile":"smoke",
                 "egressHosts":["*.example.com"]}]"#,
        );
        let err = malformed.check(&profiles()).unwrap_err();
        assert!(err.contains("`*.example.com`"), "{err}");
    }

    #[test]
    fn org_sync_needs_its_acting_user() {
        let err =
            WorkspaceSyncConfig::parse(vec!["acme".into()], Some(" ".into()), None).unwrap_err();
        assert!(err.contains("GITHUB_ORG_SYNC_USER_ID"), "{err}");
        assert!(WorkspaceSyncConfig::parse(vec![], None, Some(String::new())).is_ok());
    }

    #[test]
    fn a_misspelled_field_fails_the_parse() {
        assert!(
            WorkspaceIdentityGrants::parse(
                r#"[{"repository":"a/b","workspace":"default","serviceAccount":"x"}]"#
            )
            .is_err()
        );
        for removed in ["networkProfile", "sandboxServiceAccount", "zone"] {
            assert!(
                WorkspaceIdentityGrants::parse(&format!(
                    r#"[{{"repository":"a/b","workspace":"default","{removed}":"x"}}]"#
                ))
                .is_err(),
                "{removed}"
            );
        }
    }
}
