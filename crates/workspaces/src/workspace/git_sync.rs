//! What a repository's sync still does with workspaces: warn about the
//! `.moatless/` files it no longer reads, and rebuild the catalog so a newly
//! registered repository gets its default Workspace.

use std::sync::Arc;

use tracing::{info, warn};

use crate::repository::config_reader::fetch_provider_file;
use crate::repository::error::RepositoryError;
use crate::repository::models::Repository;
use crate::repository::remote::require_host_repo;
use crate::workspace::catalog::WorkspaceCatalog;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::{Actor, ScopeContext};
use moatless_workspace_types::repository::{RepositoryRemote, SourceControlRepo};
use moatless_workspace_types::schemas::workspace::{WorkspaceSyncSummary, WorkspaceSyncWarning};

/// The files a repository once declared its Workspaces in, and what each
/// reader is told instead.
const RETIRED_CONFIG: [(&str, &str); 2] = [
    (
        ".moatless/workspaces.json",
        "not read: Workspaces are declared in the deployment's Helm values",
    ),
    (
        ".moatless/config.json",
        "not read: Workspaces are declared in the deployment's Helm values",
    ),
];

/// A warning for each retired file the repository still carries.
///
/// A fetch failure answers no warning: it exists to explain config that has
/// no effect, and inventing one from an unreachable provider would explain the
/// wrong thing.
async fn retired_config_warnings(
    drivers: &SourceControlDrivers,
    remote: &RepositoryRemote,
    branch: Option<&str>,
    token: Option<&str>,
) -> Vec<WorkspaceSyncWarning> {
    let mut warnings = Vec::new();
    for (path, message) in RETIRED_CONFIG {
        if let Ok(Some(_)) = fetch_provider_file(drivers, remote, path, branch, token).await {
            warnings.push(WorkspaceSyncWarning {
                path: path.to_string(),
                message: message.to_string(),
            });
        }
    }
    warnings
}

/// What [`GitSyncService::default_branch_head`] read.
pub struct BranchHead {
    pub sha: String,
    /// Whether a credential was presented. An unauthenticated read spends
    /// GitHub's shared per-IP budget of 60 requests an hour.
    pub authenticated: bool,
}

/// The workspace side of a repository's sync, and the git-host reads it and
/// the default-branch watch share.
pub struct GitSyncService {
    catalog: Arc<WorkspaceCatalog>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    drivers: Arc<SourceControlDrivers>,
}

impl GitSyncService {
    pub(crate) fn new(
        catalog: Arc<WorkspaceCatalog>,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
        drivers: Arc<SourceControlDrivers>,
    ) -> Self {
        Self {
            catalog,
            git_host_tokens,
            drivers,
        }
    }

    /// The catalog this sync rebuilds.
    pub fn catalog(&self) -> &Arc<WorkspaceCatalog> {
        &self.catalog
    }

    /// Warn about each retired `.moatless/` file `repo` still carries, then
    /// rebuild the catalog.
    ///
    /// Best-effort/non-fatal: callers log the outcome.
    pub async fn sync_repo_workspaces_for(
        &self,
        repo: &Repository,
        scope: &ScopeContext,
    ) -> Result<WorkspaceSyncSummary, RepositoryError> {
        let mut summary = WorkspaceSyncSummary::default();
        if let Some(remote) = repo.remote.as_ref() {
            let host_repo = require_host_repo(remote)?;
            let token = self.resolve_sync_token(scope, host_repo).await;
            summary.warnings = retired_config_warnings(
                &self.drivers,
                remote,
                repo.default_branch.as_deref(),
                token.as_deref(),
            )
            .await;
            for warning in &summary.warnings {
                warn!(
                    repository_id = %repo.id,
                    path = %warning.path,
                    "Repository declares workspaces in a file the sync no longer reads"
                );
            }
        }
        self.catalog.rebuild_after_change().await;
        Ok(summary)
    }

    /// The commit sha a repository's default branch points at, read with the
    /// credential `scope` resolves.
    ///
    /// Errors where the host's driver reads no head, and on any answer but a sha.
    pub async fn default_branch_head(
        &self,
        repo: &Repository,
        scope: &ScopeContext,
    ) -> Result<BranchHead, RepositoryError> {
        let remote = repo
            .remote
            .as_ref()
            .ok_or_else(|| RepositoryError::BadRequest("Repository has no remote URL".into()))?;
        let host_repo = require_host_repo(remote)?;
        let token = self.resolve_sync_token(scope, host_repo).await;
        let sha = crate::repository::config_reader::branch_head(
            &self.drivers,
            remote,
            repo.default_branch.as_deref(),
            token.as_deref(),
        )
        .await?;
        Ok(BranchHead {
            sha,
            authenticated: token.is_some(),
        })
    }

    /// Every repository `owner` holds, listed with the caller's credential for
    /// its host.
    pub async fn owner_repositories(
        &self,
        scope: &ScopeContext,
        owner: &moatless_types::source_control::SourceControlOwner,
    ) -> Result<moatless_ports::source_control::OrganizationListing, RepositoryError> {
        let driver = self
            .drivers
            .for_host(owner.provider, &owner.host)
            .await
            .map_err(crate::repository::config_reader::provider_error)?;
        let account = driver.credentials.account(&owner.as_repo());
        let token = self
            .git_host_tokens
            .token(&Actor::caller(scope), &account)
            .await
            .map_err(|e| RepositoryError::ProviderError(format!("no token for {owner}: {e}")))?;
        driver
            .source_control
            .list_owner_repositories(&owner.owner, &token)
            .await
            .map_err(crate::repository::config_reader::provider_error)
    }
}

impl GitSyncService {
    /// The caller's own token for the sync, best-effort — an unauthenticated
    /// probe still works for a public repository.
    ///
    /// One rule on every host: the person who asked for the sync is the person
    /// it runs as.
    async fn resolve_sync_token(
        &self,
        scope: &ScopeContext,
        repo: &SourceControlRepo,
    ) -> Option<String> {
        match self
            .git_host_tokens
            .token(&Actor::caller(scope), &repo.credential_account())
            .await
        {
            Ok(token) => Some(token),
            Err(e) => {
                warn!(error = %e, "Workspace sync: probing unauthenticated");
                None
            }
        }
    }
}

/// Run [`GitSyncService::sync_repo_workspaces_for`], logging what it found.
pub async fn log_workspace_sync_for(
    git_sync: &GitSyncService,
    repo: &Repository,
    scope: &ScopeContext,
    phase: &str,
) -> WorkspaceSyncSummary {
    match git_sync.sync_repo_workspaces_for(repo, scope).await {
        Ok(summary) => {
            if !summary.warnings.is_empty() {
                info!(
                    repository_id = %repo.id,
                    warnings = summary.warnings.len(),
                    phase,
                    "Synced repository workspaces"
                );
            }
            summary
        }
        Err(e) => {
            warn!(repository_id = %repo.id, error = %e, phase, "Failed to sync repository workspaces");
            WorkspaceSyncSummary::default()
        }
    }
}
