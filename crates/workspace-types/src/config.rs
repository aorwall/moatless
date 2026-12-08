//! The Workspaces a deployment declares in Helm: each `workspaces` entry, and
//! the `workspaceDefaults` every registered repository's own Workspace gets.
//!
//! `moatless_core::declared_workspaces` parses and validates both.

use std::collections::{BTreeMap, HashMap};

use moatless_types::source_control::PolicyCapability;
use moatless_types::user::UserRef;
use serde::Deserialize;

use crate::workspace::{LanguageServer, ResourceConfig, ScriptConfig, WorkspaceIcon};

/// One Helm `workspaces` entry: everything the Workspace with id `ws_<key>`
/// is, including the fields only the deployment may set.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// Unique among entries; the Workspace's id is `ws_<key>`.
    pub key: String,
    /// Ids the Workspace had before, rewritten to its id in every table that
    /// references one, so their Tasks keep resolving.
    #[serde(default)]
    pub previous_ids: Vec<String>,
    /// Stands in for its primary repository's default Workspace, which is then
    /// not derived.
    #[serde(default)]
    pub replaces_default: bool,
    /// Defaults to `key`.
    pub name: Option<String>,
    pub description: Option<String>,
    pub icon: Option<WorkspaceIcon>,
    /// Registered global repositories by URL. Empty places none.
    #[serde(default)]
    pub repos: Vec<WorkspaceRepoRef>,
    pub docker_image: Option<String>,
    pub docker_access: Option<bool>,
    pub system_prompt: Option<String>,
    pub setup_commands: Option<Vec<String>>,
    pub env_vars: Option<HashMap<String, String>>,
    pub scripts: Option<Vec<ScriptConfig>>,
    pub resources: Option<ResourceConfig>,
    pub language_servers: Option<Vec<LanguageServer>>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub linear_team: Option<String>,
    /// The sandbox profile its sandboxes run as. Without one they take their
    /// people's role default.
    pub profile: Option<String>,
    /// Node labels merged over the deployment-wide selector.
    pub node_selector: Option<BTreeMap<String, String>>,
    /// The user the Workspace is private to. Unset makes it global.
    pub owner: Option<UserRef>,
    /// The identity every Task on it acts as on a git host, outranking the
    /// Task's own owner.
    pub run_as: Option<UserRef>,
    /// The `availability: granted` service proxies it may use.
    pub services: Option<Vec<String>>,
    /// What the GitHub and git proxies let it write beyond its placed
    /// repositories' pull requests and feature branches.
    pub github_policy: Option<GitHubPolicy>,
    /// Host patterns a `CONNECT` tunnel from the zone of [`Self::profile`] may
    /// open besides the zone's own `allowedHosts`.
    #[serde(default)]
    pub egress_hosts: Vec<String>,
    /// The Plugin Skills its Tasks get, by plugin name, `"*"` meaning every
    /// skill. Set, it replaces the global defaults there, and personal
    /// records still apply on top of it.
    pub plugins: Option<DeclaredPlugins>,
    /// The Access policy every Task on it meets: a name under
    /// `accessPolicies.policies`.
    pub policy: Option<String>,
}

/// Skill names by plugin name, as [`WorkspaceConfig::plugins`] declares them.
/// arch-allow(floor-type-admission): part of the `WorkspaceConfig` contract.
pub type DeclaredPlugins = BTreeMap<String, Vec<String>>;

/// Helm's `workspaceDefaults`: the run configuration of every default
/// Workspace derived from a registered repository.
///
/// arch-allow(floor-type-admission): part of the `WorkspaceConfig` contract.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceDefaults {
    pub docker_image: Option<String>,
    pub docker_access: Option<bool>,
    pub system_prompt: Option<String>,
    pub setup_commands: Option<Vec<String>>,
    pub env_vars: Option<HashMap<String, String>>,
    pub scripts: Option<Vec<ScriptConfig>>,
    pub resources: Option<ResourceConfig>,
    pub language_servers: Option<Vec<LanguageServer>>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    /// The [`WorkspaceConfig::policy`] of every derived default Workspace.
    pub policy: Option<String>,
}

impl WorkspaceDefaults {
    /// The entry a repository's derived default Workspace is built from.
    pub fn entry(&self, key: String, name: String) -> WorkspaceConfig {
        WorkspaceConfig {
            key,
            name: Some(name),
            docker_image: self.docker_image.clone(),
            docker_access: self.docker_access,
            system_prompt: self.system_prompt.clone(),
            setup_commands: self.setup_commands.clone(),
            env_vars: self.env_vars.clone(),
            scripts: self.scripts.clone(),
            resources: self.resources.clone(),
            language_servers: self.language_servers.clone(),
            default_model: self.default_model.clone(),
            default_effort: self.default_effort.clone(),
            policy: self.policy.clone(),
            ..WorkspaceConfig::default()
        }
    }
}

/// A repository a [`WorkspaceConfig`] places.
///
/// arch-allow(floor-type-admission): part of the `WorkspaceConfig` contract.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceRepoRef {
    pub url: String,
    /// Overrides the repository's default branch.
    pub branch: Option<String>,
    pub mount_name: Option<String>,
    /// The repository diffs, pull requests and `AGENTS.md` come from. The
    /// first ref is primary when none says so.
    #[serde(default)]
    pub primary: bool,
}

/// A [`WorkspaceConfig`]'s `githubPolicy`.
///
/// arch-allow(floor-type-admission): part of the `WorkspaceConfig` contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitHubPolicy {
    #[serde(default)]
    pub capabilities: Vec<PolicyCapability>,
    /// github.com repositories as `owner/name` the Workspace may write to
    /// without placing them.
    #[serde(default)]
    pub extra_repos: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_reads_every_field_and_refuses_an_unknown_one() {
        let entry: WorkspaceConfig = serde_json::from_str(
            r#"{"key":"triage","previousIds":["ws_1"],"repos":[{"url":"https://x/a"}],
                "setupCommands":["bun install"],"languageServers":["rust"],
                "icon":{"kind":"emoji","emoji":"x"},
                "owner":{"bot":{"appKey":"ops"}},"runAs":{"identity":"google|1"},
                "githubPolicy":{"capabilities":["merge"]},"egressHosts":[".x.io"]}"#,
        )
        .unwrap();
        assert_eq!(entry.previous_ids, ["ws_1"]);
        assert_eq!(entry.language_servers, Some(vec![LanguageServer::Rust]));
        assert_eq!(
            entry.github_policy.unwrap().capabilities,
            [PolicyCapability::Merge]
        );
        for unknown in [
            r#"{"key":"k","codeExecution":{}}"#,
            r#"{"key":"k","placeRepository":false}"#,
            r#"{"key":"k","repos":[{"url":"u","ref":"main"}]}"#,
            r#"{"key":"k","languageServers":["cobol"]}"#,
            r#"{"key":"k","skills":{"enable":["p"]}}"#,
        ] {
            assert!(
                serde_json::from_str::<WorkspaceConfig>(unknown).is_err(),
                "{unknown}"
            );
        }
    }
}
