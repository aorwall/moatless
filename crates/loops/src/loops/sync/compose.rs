//! Loop synchronization dependencies.

use super::fetcher::DriverLoopFetcher;
use super::reconcile::LoopSyncService;
use crate::loops::activation::DeclaredLoopActivation;
use crate::loops::dao::LoopDao;
use moatless_adapter_model::connections::ConnectionRouting;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::task::TagResolver;
use moatless_source_control::SourceControlDrivers;
use moatless_workspace_ports::WorkspaceResolver;
use std::sync::Arc;

impl LoopSyncService {
    pub(crate) fn new(
        adapter_connections: Arc<ConnectionRouting>,
        loops: Arc<LoopDao>,
        tags: Arc<dyn TagResolver>,
        workspaces: Arc<dyn WorkspaceResolver>,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
        drivers: Arc<SourceControlDrivers>,
        activation: Option<Arc<DeclaredLoopActivation>>,
    ) -> Self {
        Self {
            fetcher: DriverLoopFetcher::new(drivers),
            adapter_connections,
            loops,
            tags,
            workspaces,
            git_host_tokens,
            activation,
        }
    }
}
