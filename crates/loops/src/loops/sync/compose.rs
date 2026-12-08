//! Loop synchronization dependencies.

use super::fetcher::DriverLoopFetcher;
use super::reconcile::LoopSyncService;
use crate::loops::activation::DeclaredLoopActivation;
use crate::loops::dao::LoopDao;
use moatless_adapter_model::connections::ConnectionRouting;
use moatless_core::access_policies::AccessPolicies;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::task::TagResolver;
use moatless_source_control::SourceControlDrivers;
use moatless_workspace_ports::WorkspaceResolver;
use std::sync::Arc;

/// What Helm declares that a Loop sync applies.
pub struct SyncDeclarations {
    /// Applied after every reconcile; `None` leaves stored activation alone.
    pub activation: Option<Arc<DeclaredLoopActivation>>,
    pub access_policies: Arc<AccessPolicies>,
}

impl LoopSyncService {
    pub(crate) fn new(
        adapter_connections: Arc<ConnectionRouting>,
        loops: Arc<LoopDao>,
        tags: Arc<dyn TagResolver>,
        workspaces: Arc<dyn WorkspaceResolver>,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
        drivers: Arc<SourceControlDrivers>,
        declarations: SyncDeclarations,
    ) -> Self {
        Self {
            fetcher: DriverLoopFetcher::new(drivers),
            adapter_connections,
            loops,
            tags,
            workspaces,
            git_host_tokens,
            activation: declarations.activation,
            access_policies: declarations.access_policies,
        }
    }
}
