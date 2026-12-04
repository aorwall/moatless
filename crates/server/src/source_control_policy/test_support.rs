//! Fixtures for the policy's tests.

use std::sync::Arc;

use moatless_core::proxy_rules::ProxyPolicyMode;
use moatless_core::workspace_identity_grants::WorkspaceIdentityGrant;
use moatless_workspace_ports::WorkspaceResolver;

use super::policy::WorkspacePolicy;
use crate::proxy::grants::GrantReader;

struct FixedGrant(Option<WorkspaceIdentityGrant>);

#[async_trait::async_trait]
impl GrantReader for FixedGrant {
    async fn grant_for(&self, _: &str) -> Result<Option<WorkspaceIdentityGrant>, String> {
        Ok(self.0.clone())
    }
}

/// A policy over `workspaces`' placements, with `grant` for every Workspace.
pub(crate) fn policy(
    mode: ProxyPolicyMode,
    workspaces: Arc<dyn WorkspaceResolver>,
    grant: Option<WorkspaceIdentityGrant>,
) -> Arc<WorkspacePolicy> {
    Arc::new(WorkspacePolicy::new(
        mode,
        Default::default(),
        workspaces,
        Arc::new(FixedGrant(grant)),
    ))
}

use moatless_core::workspace_identity_grants::GitHubPolicyGrant;
use moatless_ports::source_control::PolicyScope;
use moatless_types::source_control::PolicyCapability;
use moatless_workspace_types::repository::{
    Repository, RepositoryKind, RepositoryRemote, SourceControlProviderKind, SourceControlRepo,
};

/// A github.com repository row with `default_branch`.
pub(crate) fn github_repository(slug: &str, default_branch: Option<&str>) -> Repository {
    let (owner, name) = slug.split_once('/').unwrap_or((slug, ""));
    Repository {
        id: slug.to_string(),
        name: name.to_string(),
        kind: RepositoryKind::Git,
        remote: Some(RepositoryRemote {
            url: format!("https://github.com/{slug}.git"),
            host_repo: Some(SourceControlRepo::github(owner, name)),
        }),
        default_branch: default_branch.map(str::to_string),
        description: None,
        provider: Some(SourceControlProviderKind::Github),
        scope: moatless_types::access_control::Scope::Global,
        owner_user_id: None,
        created_by: None,
        deleted: false,
        created_at: None,
        updated_at: None,
    }
}

/// `soaplabs/moatless` placed with default branch `develop`, plus
/// `capabilities` and `soaplabs/extra` as an extra repository.
pub(crate) fn scope(capabilities: &[PolicyCapability]) -> PolicyScope {
    let placed = github_repository("soaplabs/moatless", Some("develop"));
    super::scope::build(
        [&placed],
        Some(&GitHubPolicyGrant {
            capabilities: capabilities.to_vec(),
            extra_repos: vec!["soaplabs/extra".to_string()],
        }),
        &Default::default(),
        "user-1",
    )
}
