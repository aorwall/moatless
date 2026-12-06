//! The Helm entry a proxy reads per request.

use std::sync::Arc;

use async_trait::async_trait;
use moatless_workspace_types::config::WorkspaceConfig;

/// Reads the Helm entry a Workspace was built from.
#[async_trait]
pub trait EntryReader: Send + Sync {
    async fn entry_for(&self, workspace_id: &str) -> Result<Option<Arc<WorkspaceConfig>>, String>;
}

#[async_trait]
impl EntryReader for moatless_workspaces::workspace::catalog::WorkspaceCatalog {
    async fn entry_for(&self, workspace_id: &str) -> Result<Option<Arc<WorkspaceConfig>>, String> {
        Ok(self.get(workspace_id).map(|w| w.config.clone()))
    }
}
