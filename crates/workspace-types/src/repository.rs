//! Repository: a connection to a git repo, and the host it lives on.
//!
//! Run configuration belongs to the Workspace, not here. A Task references a
//! Workspace, never a Repository directly.

use chrono::{DateTime, Utc};

use moatless_types::access_control::Scope;

crate::string_enum!(
    /// Kind of repository source.
    RepositoryKind {
        Git => "git",
        Remote => "remote",
        Template => "template",
    }
);

pub use moatless_types::source_control::{
    GITHUB_HOST, GITLAB_HOST, SourceControlProviderKind, SourceControlRepo,
};

/// A connection to a git repo — its name, remote URL, default branch, and host.
#[derive(Debug, Clone)]
pub struct Repository {
    pub id: String,
    pub name: String,
    pub kind: RepositoryKind,
    pub remote: Option<RepositoryRemote>,
    pub default_branch: Option<String>,
    pub description: Option<String>,
    /// The git host this repository lives on. `None` when it was never set or
    /// the persisted value is one this build does not know.
    pub provider: Option<SourceControlProviderKind>,
    pub scope: Scope,
    pub owner_user_id: Option<String>,
    pub created_by: Option<String>,
    pub deleted: bool,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// Remote facts resolved by the workspace domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryRemote {
    pub url: String,
    pub host_repo: Option<SourceControlRepo>,
}
