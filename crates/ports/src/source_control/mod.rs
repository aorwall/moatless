//! A source control driver: one provider kind at one host, split into facets
//! named after T3 Code's `SourceControlDriver`.
//!
//! The driver crates (`crates/source-control-*`) implement the facets, and
//! `moatless-source-control` hands out one cached instance per kind and host.

mod driver;
mod facets;

pub use driver::{DriverFactory, SourceControlDriver};
#[cfg(feature = "test-support")]
pub use facets::MockProviderCredentials;
pub use facets::{
    BranchList, DirectoryEntry, DirectoryEntryKind, NewPullRequest, OrganizationListing,
    OrganizationRepository, PostedComment, ProviderCredentials, PullRequest, PullRequestEdit,
    PullRequestState, PullRequests, SourceControl, SourceControlError,
};
