//! Hand-written typed HTTP client for the Moatless API.

mod artifacts;
mod client;
mod collections;
mod error;
mod memory;
mod with_raw;

pub use artifacts::{ArtifactData, InlineArtifact, PageOptions};
pub use client::ApiClient;
pub use error::ApiError;
pub use memory::{AdminMemoryListQuery, MemoryListQuery};
pub use with_raw::WithRaw;

/// Wire contracts used by the Rust client.
pub mod types {
    pub use moatless_api_schemas::*;
    pub use moatless_workspace_types::schemas::{plugin, repository, workspace};
}
