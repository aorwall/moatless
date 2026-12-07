//! Workspace implementations of cross-crate capabilities.
//!
//! `WorkspaceProjection` folds what a Sandbox plan reads — the catalog's
//! Workspace and placements, the placed repositories and the plugin
//! activations — into the projection the port publishes.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_types::access_control::{Actor, ScopeContext};
use moatless_types::store::StoreError;
use moatless_workspace_ports::{
    PluginDeliveries, PluginDelivery, RepoPlacement, RepositoryReader, ResolvedWorkspace,
    WorkspaceCredentialReader, WorkspaceResolver,
};
use moatless_workspace_types::repository::Repository;
use uuid::Uuid;

use crate::plugin::Plugins;
use crate::plugin::activation;
use crate::plugin::models::Plugin;
use crate::plugin::sync::PluginSyncService;
use crate::repository::dao::RepositoryDao;
use crate::workspace::catalog::{CatalogWorkspace, WorkspaceCatalog};
use crate::workspace::credentials::WorkspaceCredentialService;
use crate::workspace::dao::WorkspaceDao;
use crate::workspace::models::Workspace;
use moatless_workspace_types::config::DeclaredPlugins;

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

    /// The registered plugins `declared` names, or without it those a
    /// declared record for everyone or for `user_id` names.
    async fn activated_plugins(
        &self,
        user_id: Uuid,
        declared: Option<&DeclaredPlugins>,
    ) -> Result<Vec<Plugin>, StoreError> {
        let store = self.plugins.store();
        let registered = store
            .list_all()
            .await
            .map_err(|e| StoreError::with_source("list plugins", e))?;
        if let Some(declared) = declared {
            return Ok(registered
                .into_iter()
                .filter(|p| declared.contains_key(&p.name))
                .collect());
        }
        let catalog = self.plugins.catalog();
        let personal = catalog.personal_plugin_records(user_id);
        Ok(registered
            .into_iter()
            .filter(|p| {
                catalog.everyone_plugin_records().contains_key(&p.name)
                    || personal.as_ref().is_some_and(|r| r.contains_key(&p.name))
            })
            .collect())
    }
}

fn project(catalog: &CatalogWorkspace) -> ResolvedWorkspace {
    let workspace = catalog.workspace.clone();
    ResolvedWorkspace {
        id: workspace.id,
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
        services: workspace.services.unwrap_or_default(),
        run_as_user_id: workspace.run_as_user_id,
        deleted: workspace.deleted,
    }
}

#[async_trait]
impl WorkspaceResolver for WorkspaceProjection {
    async fn resolve(&self, workspace_id: &str) -> Result<Option<ResolvedWorkspace>, StoreError> {
        Ok(self.workspaces.get(workspace_id).as_deref().map(project))
    }

    async fn placements(&self, workspace_id: &str) -> Result<Vec<RepoPlacement>, StoreError> {
        let placements = self
            .workspaces
            .find_repos(workspace_id)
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
        workspace_id: &str,
    ) -> Result<PluginDeliveries, StoreError> {
        // Synced first: the sandbox prunes every skill these names omit, so a
        // stale snapshot deletes the skills upstream added since. Only plugins
        // a record here names; with no run-as identity there is no credential
        // to read a private plugin as.
        let declared = self.workspaces.declared_plugins(workspace_id);
        if let (Some(sync), Some(user_id)) = (&self.plugin_sync, user_id) {
            sync.sync_live(
                &Actor::of(user_id.to_string()).on_workspace(Some(workspace_id)),
                &self.activated_plugins(user_id, declared.as_ref()).await?,
            )
            .await;
        }
        let (picked, removed) =
            activation::resolve_with_deselected_for(&self.plugins, user_id, declared.as_ref())
                .await
                .map_err(|e| StoreError::with_source("resolve plugin activations", e))?;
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

    async fn names(&self, workspace_ids: &[String]) -> Result<HashMap<String, String>, StoreError> {
        if workspace_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let pairs = self
            .workspaces
            .find_names_by_ids(workspace_ids)
            .await
            .map_err(|e| StoreError::with_source("batch read workspace names", e))?;
        Ok(pairs.into_iter().collect())
    }

    async fn describe(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Option<Workspace>, StoreError> {
        self.workspaces
            .find_by_id(workspace_id, ctx)
            .await
            .map_err(|e| StoreError::with_source(format!("read workspace {workspace_id}"), e))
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

#[async_trait]
impl WorkspaceCredentialReader for WorkspaceCredentialService {
    async fn resolve_env(&self, workspace_id: &str) -> Result<HashMap<String, String>, StoreError> {
        WorkspaceCredentialService::resolve_env(self, workspace_id)
            .await
            .map_err(|e| {
                StoreError::with_source(
                    format!("resolve pinned credentials for workspace {workspace_id}"),
                    e,
                )
            })
    }
}

#[async_trait]
impl moatless_identity::git_credential_overrides::GitCredentialOverrides
    for WorkspaceCredentialService
{
    async fn token(
        &self,
        workspace_id: &str,
        provider: moatless_types::source_control::SourceControlProviderKind,
    ) -> Result<Option<String>, StoreError> {
        let Some(pin) =
            moatless_workspace_types::workspace::WorkspaceCredentialProvider::git_host(provider)
        else {
            return Ok(None);
        };
        let key = pin.env_key();
        let mut env = WorkspaceCredentialReader::resolve_env(self, workspace_id).await?;
        Ok(env.remove(key).filter(|token| !token.is_empty()))
    }
}
