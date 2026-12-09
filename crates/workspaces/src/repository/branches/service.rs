use super::super::access::git_host_token_error;
use super::super::dao::RepositoryDao;
use super::super::error::RepositoryError;
use super::super::models::RepositoryPatch;
use super::super::schemas::{BranchEntry, BranchListResponse};
use crate::repository::remote::require_host_repo;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::source_control::SourceControlError;
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::{Actor, ScopeContext};
use std::sync::Arc;
use tracing::{info, warn};

/// Lists repository branches with one credential gate, through the host's
/// source control driver.
pub struct RepositoryBranchService {
    repositories: Arc<dyn RepositoryDao>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    drivers: Arc<SourceControlDrivers>,
}

impl RepositoryBranchService {
    /// Bind branch listing to the stores, credential issuer and drivers.
    pub(crate) fn new(
        repositories: Arc<dyn RepositoryDao>,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
        drivers: Arc<SourceControlDrivers>,
    ) -> Self {
        Self {
            repositories,
            git_host_tokens,
            drivers,
        }
    }

    /// List visible repository branches with the caller's own credential.
    pub async fn list_branches(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
    ) -> Result<BranchListResponse, RepositoryError> {
        let Self {
            repositories,
            git_host_tokens,
            ..
        } = self;
        let repo = repositories
            .find_by_id(repository_id, ctx)
            .await?
            .ok_or_else(|| RepositoryError::NotFound(repository_id.to_string()))?;

        if repo.default_branch.is_none() {
            info!(repository_id = %repository_id, "No default branch set, fetching from provider");
        }

        let remote = repo.remote.as_ref().ok_or_else(|| {
            RepositoryError::BadRequest("Repository has no remote URL".to_string())
        })?;

        let host_repo = require_host_repo(remote)?;
        let driver = self
            .drivers
            .for_repo(host_repo)
            .await
            .map_err(crate::repository::config_reader::provider_error)?;

        // The viewer's own credential: a shared repository doesn't lend its
        // owner's access to whoever opens it.
        let access_token = git_host_tokens
            .token(&Actor::caller(ctx), &host_repo.credential_account())
            .await
            .map_err(git_host_token_error)?;

        let result = driver
            .source_control
            .list_branches(host_repo, &access_token)
            .await
            .map_err(|e| branch_error(e, driver.definition.label))?;

        let default_branch = repo
            .default_branch
            .clone()
            .or(result.default_branch.clone());

        if repo.default_branch.is_none()
            && let Some(ref branch) = default_branch
        {
            let patch = RepositoryPatch {
                default_branch: Some(Some(branch.clone())),
                ..Default::default()
            };
            if let Err(e) = repositories.update(repository_id, &patch, ctx).await {
                warn!(repository_id = %repository_id, error = %e, "Failed to persist default branch");
            }
        }

        let branches = result.branches;

        // Sort: default branch first, then alphabetical
        let mut entries: Vec<BranchEntry> = branches
            .into_iter()
            .map(|name| {
                let is_default = default_branch.as_deref() == Some(&name);
                BranchEntry { name, is_default }
            })
            .collect();

        entries.sort_by(|a, b| match (a.is_default, b.is_default) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.cmp(&b.name),
        });

        Ok(BranchListResponse {
            branches: entries,
            default_branch,
        })
    }
}

/// A listing failure, naming the remedy where the credential was refused.
fn branch_error(e: SourceControlError, label: &str) -> RepositoryError {
    match e {
        SourceControlError::Unauthorized { .. } => RepositoryError::Forbidden(format!(
            "Cannot access repository. Your {label} token may lack the required permissions. \
             Try reconnecting your {label} account in Settings."
        )),
        SourceControlError::RepositoryForbidden { .. } => RepositoryError::Forbidden(format!(
            "Repository not found or not accessible. If this is a private repository, \
             ensure your {label} token has access."
        )),
        other => crate::repository::config_reader::provider_error(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::models::Repository;
    use crate::repository::mutations::preserved_user_scope;
    use moatless_types::access_control::Scope;
    use moatless_types::source_control::SourceControlProviderKind;
    use moatless_workspace_types::repository::RepositoryKind;

    fn repository(scope: Scope, owner_user_id: Option<&str>) -> Repository {
        Repository {
            id: "repo-1".to_string(),
            name: "repo".to_string(),
            kind: RepositoryKind::Remote,
            remote: Some("https://github.com/acme/repo.git".to_string()).map(|url| {
                crate::repository::remote::resolve_remote(
                    Some(SourceControlProviderKind::Github),
                    url,
                )
            }),
            default_branch: None,
            description: None,
            provider: Some(SourceControlProviderKind::Github),
            scope,
            owner_user_id: owner_user_id.map(str::to_string),
            created_by: Some("creator".to_string()),
            deleted: false,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn resubmitting_user_scope_preserves_owner() {
        let existing = repository(Scope::User, Some("original-owner"));
        let owner_user_id = preserved_user_scope(&existing).unwrap();
        assert_eq!(owner_user_id, "original-owner");
    }

    #[test]
    fn ownerless_repository_cannot_move_to_user_scope() {
        let existing = repository(Scope::Global, None);
        let err = preserved_user_scope(&existing)
            .expect_err("ownerless repository needs an explicit future owner-picker");
        assert!(matches!(err, RepositoryError::BadRequest(_)));
    }
}
