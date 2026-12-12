//! Workspace implementations of cross-crate capabilities.
//!
//! `WorkspaceProjection` folds what a Sandbox plan reads — the catalog's
//! Workspace and placements, the placed repositories and the skill set
//! it delivers — into the projection the port publishes.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_types::access_control::{Actor, ScopeContext};
use moatless_types::store::StoreError;
use moatless_types::workspace::{WorkspaceId, WorkspaceRef};
use moatless_workspace_ports::{
    PluginDeliveries, PluginDelivery, RepoPlacement, RepositoryReader, ResolvedWorkspace,
    WorkspaceResolver,
};
use moatless_workspace_types::repository::Repository;
use uuid::Uuid;

use crate::plugin::Plugins;
use crate::plugin::activation;
use crate::plugin::models::Plugin;
use crate::plugin::sync::PluginSyncService;
use crate::repository::dao::RepositoryDao;
use crate::workspace::catalog::{CatalogWorkspace, WorkspaceCatalog};
use crate::workspace::dao::WorkspaceDao;
use crate::workspace::models::Workspace;

/// The catalog, repository and plugin stores behind the `WorkspaceResolver`
/// port.
pub struct WorkspaceProjection {
    workspaces: Arc<WorkspaceCatalog>,
    repositories: Arc<dyn RepositoryDao>,
    plugins: Arc<Plugins>,
    /// Refreshes stored skill names before a delivery reads them; `None` only
    /// where nothing delivers to a sandbox.
    plugin_sync: Option<Arc<PluginSyncService>>,
}

impl WorkspaceProjection {
    pub(crate) fn new(
        workspaces: Arc<WorkspaceCatalog>,
        repositories: Arc<dyn RepositoryDao>,
        plugins: Arc<Plugins>,
        plugin_sync: Option<Arc<PluginSyncService>>,
    ) -> Self {
        Self {
            workspaces,
            repositories,
            plugins,
            plugin_sync,
        }
    }

    /// The registered plugins `workspace_id`'s skill set or `user_id`'s own
    /// `skills` names.
    async fn activated_plugins(
        &self,
        user_id: Uuid,
        workspace_id: &str,
    ) -> Result<Vec<Plugin>, StoreError> {
        let store = self.plugins.store();
        let registered = store
            .list_all()
            .await
            .map_err(|e| StoreError::with_source("list plugins", e))?;
        let catalog = self.plugins.catalog();
        let personal = catalog.personal_skills(user_id);
        let named = catalog
            .skill_set(Some(workspace_id))
            .named_plugins(personal.as_deref());
        Ok(registered
            .into_iter()
            .filter(|p| named.contains(&p.name))
            .collect())
    }
}

fn project(catalog: &CatalogWorkspace) -> ResolvedWorkspace {
    let workspace = catalog.workspace.clone();
    ResolvedWorkspace {
        id: WorkspaceId::new(workspace.id),
        name: workspace.name,
        docker_image: workspace.docker_image,
        docker_access: workspace.docker_access,
        system_prompt: workspace.system_prompt,
        setup_commands: workspace.setup_commands,
        env_vars: workspace.env_vars,
        resources: workspace.resources,
        language_servers: workspace.language_servers,
        profile: catalog.config.profile.clone(),
        node_selector: workspace.node_selector,
        run_as_user_id: workspace.run_as_user_id,
        deleted: workspace.deleted,
    }
}

#[async_trait]
impl WorkspaceResolver for WorkspaceProjection {
    async fn resolve(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<ResolvedWorkspace>, StoreError> {
        Ok(self
            .workspaces
            .get(workspace_id.as_str())
            .as_deref()
            .map(project))
    }

    async fn placements(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<RepoPlacement>, StoreError> {
        let placements = self
            .workspaces
            .find_repos(workspace_id.as_str())
            .await
            .map_err(|e| {
                StoreError::with_source(
                    format!("read repo placements for workspace {workspace_id}"),
                    e,
                )
            })?;

        #[expect(clippy::disallowed_methods, reason = "the port resolves across owners")]
        let sys = ScopeContext::system();
        let mut resolved = Vec::with_capacity(placements.len());
        for placement in placements {
            let repository = self
                .repositories
                .find_by_id(&placement.repository_id, &sys)
                .await
                .map_err(|e| {
                    StoreError::with_source(
                        format!("read repository {}", placement.repository_id),
                        e,
                    )
                })?;
            resolved.push(RepoPlacement {
                repository_id: placement.repository_id,
                branch: placement.branch,
                mount_name: placement.mount_name,
                is_primary: placement.is_primary,
                position: placement.position,
                repository,
            });
        }
        Ok(resolved)
    }

    async fn plugin_deliveries(
        &self,
        user_id: Option<Uuid>,
        workspace_id: &WorkspaceId,
    ) -> Result<PluginDeliveries, StoreError> {
        let workspace_id = workspace_id.as_str();
        // Synced first: the sandbox prunes every skill these names omit, so a
        // stale snapshot deletes the skills upstream added since. Only plugins
        // a record here names; with no run-as identity there is no credential
        // to read a private plugin as.
        if let (Some(sync), Some(user_id)) = (&self.plugin_sync, user_id) {
            sync.sync_live(
                &Actor::of(user_id.to_string()),
                &self.activated_plugins(user_id, workspace_id).await?,
            )
            .await;
        }
        let (picked, removed) =
            activation::resolve_with_deselected_for(&self.plugins, user_id, Some(workspace_id))
                .await
                .map_err(|e| StoreError::with_source("resolve plugin skills", e))?;
        Ok(PluginDeliveries {
            picked: picked
                .into_iter()
                .map(|(plugin, skills)| PluginDelivery {
                    name: plugin.name,
                    git_url: plugin.git_url,
                    provider: plugin.provider,
                    skill_names: skills.names,
                    frontload_skill_names: skills.frontloaded,
                })
                .collect(),
            removed: removed.into_iter().map(|plugin| plugin.name).collect(),
        })
    }

    async fn names(
        &self,
        workspace_ids: &[WorkspaceId],
    ) -> Result<HashMap<WorkspaceId, String>, StoreError> {
        if workspace_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<String> = workspace_ids.iter().map(ToString::to_string).collect();
        let pairs = self
            .workspaces
            .find_names_by_ids(&ids)
            .await
            .map_err(|e| StoreError::with_source("batch read workspace names", e))?;
        Ok(pairs
            .into_iter()
            .map(|(id, name)| (WorkspaceId::new(id), name))
            .collect())
    }

    async fn describe(
        &self,
        ctx: &ScopeContext,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<Workspace>, StoreError> {
        self.workspaces
            .find_by_id(workspace_id.as_str(), ctx)
            .await
            .map_err(|e| StoreError::with_source(format!("read workspace {workspace_id}"), e))
    }

    async fn resolve_ref(
        &self,
        ctx: &ScopeContext,
        workspace: &WorkspaceRef,
    ) -> Result<Vec<WorkspaceId>, StoreError> {
        let name = match workspace {
            WorkspaceRef::Id(id) => {
                return Ok(self
                    .describe(ctx, id)
                    .await?
                    .map(|_| id.clone())
                    .into_iter()
                    .collect());
            }
            WorkspaceRef::Name(name) => name,
        };
        let visible = self
            .workspaces
            .list(ctx)
            .await
            .map_err(|e| StoreError::with_source("list workspaces", e))?;
        Ok(named(&visible, name))
    }

    async fn for_repository(&self, repository_id: &str) -> Result<Vec<Workspace>, StoreError> {
        self.workspaces
            .find_by_repository(repository_id)
            .await
            .map_err(|e| {
                StoreError::with_source(
                    format!("read the workspaces placing repository {repository_id}"),
                    e,
                )
            })
    }
}

/// The live Workspaces in `visible` that `name` names: the one declared under
/// it, else every one whose display name it is, compared without case.
fn named(visible: &[Workspace], name: &str) -> Vec<WorkspaceId> {
    let live = || visible.iter().filter(|w| !w.deleted);
    if let Some(declared) = live().find(|w| w.source_key.as_deref() == Some(name)) {
        return vec![WorkspaceId::new(declared.id.as_str())];
    }
    live()
        .filter(|w| w.name.eq_ignore_ascii_case(name))
        .map(|w| WorkspaceId::new(w.id.as_str()))
        .collect()
}

/// The `repositories` store, narrowed to what a peer band reads.
pub struct RepositoryProjection {
    repositories: Arc<dyn RepositoryDao>,
}

impl RepositoryProjection {
    pub(crate) fn new(repositories: Arc<dyn RepositoryDao>) -> Self {
        Self { repositories }
    }
}

#[async_trait]
impl RepositoryReader for RepositoryProjection {
    async fn describe(
        &self,
        ctx: &ScopeContext,
        repository_id: &str,
    ) -> Result<Option<Repository>, StoreError> {
        self.repositories
            .find_by_id(repository_id, ctx)
            .await
            .map_err(|e| StoreError::with_source(format!("read repository {repository_id}"), e))
    }

    async fn global_by_remote_url(&self, url: &str) -> Result<Option<Repository>, StoreError> {
        self.repositories
            .find_by_normalized_remote_url(
                &crate::repository::remote::normalize_remote_url(url),
                moatless_types::access_control::Scope::Global,
                None,
            )
            .await
            .map_err(|e| StoreError::with_source(format!("read the repository at {url}"), e))
    }

    async fn names(
        &self,
        repository_ids: &[String],
    ) -> Result<HashMap<String, String>, StoreError> {
        if repository_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let pairs = self
            .repositories
            .find_names_by_ids(repository_ids)
            .await
            .map_err(|e| StoreError::with_source("batch read repository names", e))?;
        Ok(pairs.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::make_workspace_row;

    fn workspace(id: &str, name: &str, key: Option<&str>) -> Workspace {
        let mut row = make_workspace_row(id, "u1");
        row.name = name.to_string();
        row.source_key = key.map(str::to_string);
        row
    }

    #[test]
    fn a_declared_key_resolves_to_its_id() {
        let visible = [workspace(
            "ws_prod-observability",
            "Prod observability",
            Some("prod-observability"),
        )];
        assert_eq!(
            named(&visible, "prod-observability"),
            [WorkspaceId::declared("prod-observability")]
        );
    }

    #[test]
    fn a_key_outranks_another_workspace_s_display_name() {
        let visible = [
            workspace("ws_repo_1", "infra", None),
            workspace("ws_infra", "Infrastructure", Some("infra")),
        ];
        assert_eq!(named(&visible, "infra"), [WorkspaceId::declared("infra")]);
    }

    #[test]
    fn a_display_name_matches_every_workspace_carrying_it() {
        let visible = [
            workspace("ws_repo_1", "Moatless", None),
            workspace("ws_repo_2", "moatless", None),
            workspace("ws_repo_3", "other", None),
        ];
        assert_eq!(
            named(&visible, "moatless"),
            [WorkspaceId::new("ws_repo_1"), WorkspaceId::new("ws_repo_2")]
        );
    }

    #[test]
    fn a_deleted_workspace_is_not_named() {
        let mut gone = workspace("ws_old", "old", Some("old"));
        gone.deleted = true;
        assert!(named(&[gone], "old").is_empty());
    }
}
