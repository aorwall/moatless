//! The plugin capability a host holds.

use std::sync::Arc;

use moatless_core::config::DeclaredPlugin;
use tracing::warn;

use super::dao::PluginDao;
use crate::workspace::catalog::WorkspaceCatalog;

/// The plugin and skill tables, and the declared activation records the
/// Workspace catalog holds, as a host and this crate's own routes reach them.
///
/// The store stays private to this crate; a peer band resolving what a Sandbox
/// delivers takes
/// [`moatless_workspace_ports::WorkspaceResolver::plugin_deliveries`] instead.
pub struct Plugins {
    store: Arc<dyn PluginDao>,
    catalog: Arc<WorkspaceCatalog>,
}

impl Plugins {
    pub(crate) fn new(store: Arc<dyn PluginDao>, catalog: Arc<WorkspaceCatalog>) -> Self {
        Self { store, catalog }
    }

    /// Reconcile the deployment's Plugins; see [`PluginDao::reconcile_declared`].
    /// Fetches no git, and only logs a failure.
    pub async fn reconcile_declared(&self, declared: &[DeclaredPlugin]) {
        if let Err(e) = self.store.reconcile_declared(declared).await {
            warn!(error = %e, "Could not reconcile declared plugins");
        }
    }

    /// The store, for this crate's own handlers, registry and sync service.
    pub(crate) fn store(&self) -> &dyn PluginDao {
        self.store.as_ref()
    }

    /// Where the declared activation records are read.
    pub(crate) fn catalog(&self) -> &WorkspaceCatalog {
        &self.catalog
    }
}
