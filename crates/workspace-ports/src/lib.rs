//! Contracts published by the workspace domain.

pub use moatless_workspace_types::plugin::PluginDelivery;
pub use moatless_workspace_types::repository::Repository;

mod resolution;
#[cfg(feature = "test-support")]
pub use resolution::MockWorkspaceResolver;
pub use resolution::{PluginDeliveries, RepoPlacement, ResolvedWorkspace, WorkspaceResolver};

mod repository;
#[cfg(feature = "test-support")]
pub use repository::MockRepositoryReader;
pub use repository::RepositoryReader;
