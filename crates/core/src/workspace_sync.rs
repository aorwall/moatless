//! The GitHub org sync, and what the GitHub and git proxies allow in every
//! Workspace beside its own `githubPolicy`.

use std::collections::HashMap;

use moatless_types::source_control::PolicyCapability;

/// What the GitHub and git proxies allow in every Workspace, beside its `githubPolicy`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitHubPolicyDefaults {
    /// `GITHUB_PROXY_POLICY_ORGS`: `host/owner` pairs, lowercased, whose
    /// repositories every Workspace may push branches to and open pull
    /// requests in, as if it placed them.
    pub orgs: Vec<String>,
    /// `GITHUB_PROXY_POLICY_RUN_AS`: the capabilities a request made as a
    /// run-as user holds in every Workspace, keyed by user id.
    pub run_as: HashMap<String, Vec<PolicyCapability>>,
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
    pub fn run_as_capabilities(&self, user: &str) -> &[PolicyCapability] {
        self.run_as.get(user).map_or(&[], Vec::as_slice)
    }
}

/// Whether `part` is a valid owner or repository name.
pub(crate) fn valid_slug_part(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The org sync settings.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceSyncConfig {
    /// `GITHUB_ORG_SYNC_ORGS`: the organizations (or users) whose
    /// repositories are registered as global repositories, each a bare GitHub
    /// owner or `<provider>:<host>/<owner>`. Empty disables the org sync.
    pub github_orgs: Vec<String>,
    /// `GITHUB_ORG_SYNC_USER_ID`: the user whose GitHub credential lists the
    /// organizations, recorded as the creator of each repository it registers.
    pub github_org_sync_user_id: Option<String>,
}

impl WorkspaceSyncConfig {
    /// Builds the settings from the two env values; blank reads as unset.
    pub fn parse(
        github_orgs: Vec<String>,
        github_org_sync_user_id: Option<String>,
    ) -> Result<Self, String> {
        let github_org_sync_user_id = github_org_sync_user_id.filter(|id| !id.trim().is_empty());
        if !github_orgs.is_empty() && github_org_sync_user_id.is_none() {
            return Err(
                "GITHUB_ORG_SYNC_ORGS is set but GITHUB_ORG_SYNC_USER_ID is not".to_string(),
            );
        }
        Ok(Self {
            github_orgs,
            github_org_sync_user_id,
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
            [PolicyCapability::Approve, PolicyCapability::Merge]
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
    fn org_sync_needs_its_acting_user() {
        let err = WorkspaceSyncConfig::parse(vec!["acme".into()], Some(" ".into())).unwrap_err();
        assert!(err.contains("GITHUB_ORG_SYNC_USER_ID"), "{err}");
        assert!(WorkspaceSyncConfig::parse(vec![], None).is_ok());
    }
}
