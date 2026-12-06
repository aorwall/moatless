//! The workspace capability a host holds.

use std::collections::HashMap;
use std::sync::Arc;

use moatless_types::access_control::ScopeContext;
use moatless_workspace_types::workspace::{ScriptConfig, checkout_mount_names};

use super::catalog::WorkspaceCatalog;
use super::dao::WorkspaceDao;
use super::models::{CheckoutPlacementRow, ListedWorkspace, PlacedCheckout, WorkspaceRepo};

/// The workspace catalog, as a host and this crate's own routes reach it.
///
/// A peer band that resolves a workspace to run a Sandbox takes
/// [`moatless_workspace_ports::WorkspaceResolver`] instead.
pub struct Workspaces {
    catalog: Arc<WorkspaceCatalog>,
}

impl Workspaces {
    pub(crate) fn new(catalog: Arc<WorkspaceCatalog>) -> Self {
        Self { catalog }
    }

    /// The store, for this crate's own handlers.
    pub(crate) fn store(&self) -> &dyn WorkspaceDao {
        self.catalog.as_ref()
    }

    /// The catalog itself.
    pub fn catalog(&self) -> &Arc<WorkspaceCatalog> {
        &self.catalog
    }

    /// The sandbox profile the Workspace `id`'s entry names, if any.
    pub(crate) fn profile(&self, id: &str) -> Option<String> {
        self.catalog.get(id)?.config.profile.clone()
    }

    /// The workspace's primary repo placement, falling back to the
    /// lowest-`position` placement when none is flagged primary.
    pub async fn find_primary_repo(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRepo>, sqlx::Error> {
        self.catalog.find_primary_repo(workspace_id).await
    }

    /// The repository a Workspace's branch picker lists. See
    /// [`WorkspaceDao::readable_primary_repository`] for when it is `None`.
    pub async fn readable_primary_repository(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        self.catalog
            .readable_primary_repository(ctx, workspace_id)
            .await
    }

    /// See [`WorkspaceDao::readable_repositories`].
    pub async fn readable_repositories(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<String>, sqlx::Error> {
        self.catalog.readable_repositories(ctx, workspace_id).await
    }

    /// See [`WorkspaceDao::scripts_unscoped`], whose precondition binds every
    /// caller.
    pub async fn scripts_unscoped(
        &self,
        workspace_id: &str,
    ) -> Result<Option<Vec<ScriptConfig>>, sqlx::Error> {
        self.catalog.scripts_unscoped(workspace_id).await
    }

    /// Where a sandbox clones each repository the Workspace places, primary
    /// first; empty when the caller may not read the live Workspace or it
    /// places none.
    pub async fn readable_checkouts(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<PlacedCheckout>, sqlx::Error> {
        if self
            .catalog
            .readable_repositories(ctx, workspace_id)
            .await?
            .is_empty()
        {
            return Ok(Vec::new());
        }
        let rows = self
            .catalog
            .find_checkout_placements(&[workspace_id.to_string()])
            .await?;
        Ok(placed_checkouts(rows)
            .remove(workspace_id)
            .unwrap_or_default())
    }

    /// Every workspace the caller may read, widened by the ids in
    /// `also_include`. See [`WorkspaceDao::list_readable_including`] for what
    /// each row states about the half it came from.
    pub async fn list_readable_including(
        &self,
        ctx: &ScopeContext,
        also_include: &[String],
    ) -> Result<Vec<ListedWorkspace>, sqlx::Error> {
        let mut listed = self
            .catalog
            .list_readable_including(ctx, also_include)
            .await?;
        let readable: Vec<String> = listed
            .iter()
            .filter(|row| row.readable)
            .map(|row| row.workspace.id.clone())
            .collect();
        let mut checkouts =
            placed_checkouts(self.catalog.find_checkout_placements(&readable).await?);
        for row in listed.iter_mut().filter(|row| row.readable) {
            row.checkouts = checkouts.remove(&row.workspace.id).unwrap_or_default();
        }
        Ok(listed)
    }
}

/// Each workspace's placements as [`PlacedCheckout`]s, named as provisioning
/// names them. `rows` come ordered by workspace, primary first.
fn placed_checkouts(rows: Vec<CheckoutPlacementRow>) -> HashMap<String, Vec<PlacedCheckout>> {
    let mut by_workspace: HashMap<String, Vec<CheckoutPlacementRow>> = HashMap::new();
    for row in rows {
        by_workspace
            .entry(row.workspace_id.clone())
            .or_default()
            .push(row);
    }
    by_workspace
        .into_iter()
        .map(|(workspace_id, rows)| {
            let names = checkout_mount_names(
                rows.iter()
                    .map(|row| (row.mount_name.as_deref(), row.remote_url.as_str())),
            );
            let checkouts = rows
                .into_iter()
                .zip(names)
                .map(|(row, mount_name)| PlacedCheckout {
                    repository_id: row.repository_id,
                    name: row.repository_name,
                    mount_name,
                    remote_url: row.remote_url,
                    is_primary: row.is_primary,
                })
                .collect();
            (workspace_id, checkouts)
        })
        .collect()
}

/// The surface a consumer's tests seed and read a workspace through.
#[cfg(any(test, feature = "test-support"))]
impl Workspaces {
    /// See [`WorkspaceCatalog::seed`].
    #[expect(
        clippy::unused_async,
        reason = "keeps the shape of the store write it replaced"
    )]
    pub async fn insert_workspace(
        &self,
        row: &super::models::Workspace,
    ) -> Result<(), sqlx::Error> {
        self.catalog.seed(row.clone(), Vec::new());
        Ok(())
    }

    pub async fn find_by_id(
        &self,
        id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<super::models::Workspace>, sqlx::Error> {
        self.catalog.find_by_id(id, ctx).await
    }

    /// See [`WorkspaceCatalog::seed_repo`].
    #[expect(
        clippy::unused_async,
        reason = "keeps the shape of the store write it replaced"
    )]
    pub async fn add_repo(
        &self,
        row: &WorkspaceRepo,
        _ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error> {
        self.catalog.seed_repo(row.clone());
        Ok(true)
    }
}
