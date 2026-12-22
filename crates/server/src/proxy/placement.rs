//! Which source-control hosts a Workspace places, the admission every
//! proxy that names a host checks.

use std::sync::Arc;

use moatless_types::source_control::SourceControlProviderKind;
use moatless_types::store::StoreError;
use moatless_types::workspace::WorkspaceId;
use moatless_workspace_ports::{RepoPlacement, WorkspaceResolver};

/// Whether `workspace_id` places a repository on `provider` at `host`.
pub(crate) async fn host_placed(
    workspaces: &Arc<dyn WorkspaceResolver>,
    workspace_id: &str,
    provider: SourceControlProviderKind,
    host: &str,
) -> Result<bool, StoreError> {
    let placements = workspaces
        .placements(&WorkspaceId::new(workspace_id))
        .await?;
    Ok(places_host(&placements, provider, host))
}

/// [`host_placed`] over `placements` already read.
pub(crate) fn places_host(
    placements: &[RepoPlacement],
    provider: SourceControlProviderKind,
    host: &str,
) -> bool {
    placements
        .iter()
        .filter_map(|p| p.repository.as_ref()?.remote.as_ref()?.host_repo.as_ref())
        .any(|placed| placed.provider() == provider && placed.host().eq_ignore_ascii_case(host))
}
