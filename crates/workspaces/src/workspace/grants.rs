//! The `WORKSPACE_IDENTITY_GRANTS` entry a Workspace holds, read per request.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use moatless_core::workspace_identity_grants::{WorkspaceIdentityGrant, WorkspaceIdentityGrants};
use moatless_types::access_control::{Scope, ScopeContext};
use moka::future::Cache;

use super::dao::WorkspaceDao;
use super::models::Workspace;
use crate::repository::dao::RepositoryDao;
use crate::repository::models::Repository;

/// Grants change only on a redeploy, and a Workspace's repository and
/// `source_key` only on a re-sync, so a lookup is safe to reuse this long.
/// A repository that leaves `Global` scope keeps its Workspaces' grants,
/// sealed profiles included, until their entries expire.
const GRANT_CACHE_TTL: Duration = Duration::from_secs(60);

/// Matches a Workspace to `WORKSPACE_IDENTITY_GRANTS` the way the git sync
/// does: only a global repository's git-declared Workspace can carry a grant.
pub struct WorkspaceGrants {
    workspaces: Arc<dyn WorkspaceDao>,
    repositories: Arc<dyn RepositoryDao>,
    grants: WorkspaceIdentityGrants,
    cache: Cache<String, Option<WorkspaceIdentityGrant>>,
}

impl WorkspaceGrants {
    pub(crate) fn new(
        workspaces: Arc<dyn WorkspaceDao>,
        repositories: Arc<dyn RepositoryDao>,
        grants: WorkspaceIdentityGrants,
    ) -> Self {
        Self {
            workspaces,
            repositories,
            grants,
            cache: Cache::builder()
                .time_to_live(GRANT_CACHE_TTL)
                .max_capacity(10_000)
                .build(),
        }
    }

    /// The grant `workspace_id` holds, or `None` for a Workspace no grant
    /// names, one that is not git-declared, or one from a non-global
    /// repository.
    pub async fn grant_for(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceIdentityGrant>, sqlx::Error> {
        if self.grants.is_empty() {
            return Ok(None);
        }
        if let Some(cached) = self.cache.get(workspace_id).await {
            return Ok(cached);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "a proxy's scope check runs before any user scope"
        )]
        let sys = ScopeContext::system();
        let Some(workspace) = self.workspaces.find_by_id(workspace_id, &sys).await? else {
            return Ok(None);
        };
        self.grant_for_row(&workspace).await
    }

    /// [`Self::grant_for`] for a row the caller already read.
    pub(crate) async fn grant_for_row(
        &self,
        workspace: &Workspace,
    ) -> Result<Option<WorkspaceIdentityGrant>, sqlx::Error> {
        if self.grants.is_empty() {
            return Ok(None);
        }
        if let Some(cached) = self.cache.get(&workspace.id).await {
            return Ok(cached);
        }
        let grant = self.lookup(workspace).await?;
        self.cache.insert(workspace.id.clone(), grant.clone()).await;
        Ok(grant)
    }

    /// [`Self::grant_for_row`] for each of `workspaces`, by Workspace id,
    /// reading the uncached rows' repositories in one query.
    pub(crate) async fn grants_for_rows(
        &self,
        workspaces: &[Workspace],
    ) -> Result<HashMap<String, Option<WorkspaceIdentityGrant>>, sqlx::Error> {
        let mut found = HashMap::with_capacity(workspaces.len());
        if self.grants.is_empty() {
            return Ok(found);
        }
        let mut missed = Vec::new();
        for workspace in workspaces {
            match self.cache.get(&workspace.id).await {
                Some(cached) => {
                    found.insert(workspace.id.clone(), cached);
                }
                None => missed.push(workspace),
            }
        }
        let mut ids: Vec<String> = missed
            .iter()
            .filter(|w| w.source_key.is_some())
            .filter_map(|w| w.source_repository_id.clone())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let repositories: HashMap<String, Repository> = if ids.is_empty() {
            Vec::new()
        } else {
            self.repositories.find_by_ids(&ids).await?
        }
        .into_iter()
        .map(|repository| (repository.id.clone(), repository))
        .collect();
        for workspace in missed {
            let grant = workspace
                .source_repository_id
                .as_ref()
                .and_then(|id| repositories.get(id))
                .and_then(|repository| self.matching(repository, workspace));
            self.cache.insert(workspace.id.clone(), grant.clone()).await;
            found.insert(workspace.id.clone(), grant);
        }
        Ok(found)
    }

    async fn lookup(
        &self,
        workspace: &Workspace,
    ) -> Result<Option<WorkspaceIdentityGrant>, sqlx::Error> {
        let (Some(repository_id), Some(_)) =
            (&workspace.source_repository_id, &workspace.source_key)
        else {
            return Ok(None);
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "a grant is matched before any user scope"
        )]
        let sys = ScopeContext::system();
        Ok(self
            .repositories
            .find_by_id(repository_id, &sys)
            .await?
            .and_then(|repository| self.matching(&repository, workspace)))
    }

    /// The grant for `workspace`'s `source_key` in `repository`, if that is a
    /// global repository on a git host.
    fn matching(
        &self,
        repository: &Repository,
        workspace: &Workspace,
    ) -> Option<WorkspaceIdentityGrant> {
        let source_key = workspace.source_key.as_ref()?;
        let host_repo = repository
            .remote
            .as_ref()
            .and_then(|remote| remote.host_repo.as_ref())
            .filter(|_| repository.scope == Scope::Global)?;
        let full_name = format!("{}/{}", host_repo.owner(), host_repo.name());
        self.grants.find(&full_name, source_key).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::dao::MockRepositoryDao;
    use crate::test_support::{make_repository_row, make_workspace_row};
    use crate::workspace::dao::MockWorkspaceDao;

    fn git_workspace(id: &str, repository: &str, key: &str) -> Workspace {
        Workspace {
            source_repository_id: Some(repository.to_string()),
            source_key: Some(key.to_string()),
            ..make_workspace_row(id, "u1")
        }
    }

    #[tokio::test]
    async fn a_batch_reads_its_repositories_once_and_then_from_cache() {
        let grants = WorkspaceIdentityGrants::parse(
            r#"[{"repository":"test/a","workspace":"default","profile":"nonprod"},
                {"repository":"test/b","workspace":"default","profile":"nonprod"}]"#,
        )
        .unwrap();
        let mut repositories = MockRepositoryDao::new();
        repositories.expect_find_by_ids().times(1).returning(|ids| {
            assert_eq!(ids, ["a", "b"]);
            let global = Repository {
                scope: Scope::Global,
                ..make_repository_row("a", "u1")
            };
            Ok(vec![global, make_repository_row("b", "u1")])
        });
        let grants = WorkspaceGrants::new(
            Arc::new(MockWorkspaceDao::new()),
            Arc::new(repositories),
            grants,
        );
        let rows = [
            git_workspace("w1", "a", "default"),
            git_workspace("w2", "a", "other"),
            git_workspace("w3", "b", "default"),
            make_workspace_row("w4", "u1"),
        ];

        for _ in 0..2 {
            let found = grants.grants_for_rows(&rows).await.unwrap();
            let profile = |id: &str| found[id].as_ref().and_then(|g| g.profile.as_deref());
            assert_eq!(profile("w1"), Some("nonprod"));
            assert_eq!(profile("w2"), None, "no grant for that key");
            assert_eq!(profile("w3"), None, "a user-scoped repository carries none");
            assert_eq!(profile("w4"), None);
        }
    }
}
