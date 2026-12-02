use async_trait::async_trait;
use moatless_types::access_control::Actor;
use moatless_types::source_control::{
    SourceControlAccount, SourceControlProviderKind, SourceControlRepo,
};

use crate::identity::GitHostTokenError;

/// Why a facet call failed. Classify by variant, never by the message.
#[derive(Debug, thiserror::Error)]
pub enum SourceControlError {
    /// This provider, or this host's version, has no such operation.
    #[error("{provider} does not support {operation}")]
    Unsupported {
        provider: SourceControlProviderKind,
        operation: &'static str,
    },

    /// The host runs a version below the kind's minimum.
    #[error("{host} runs {provider} {found}, below the supported minimum {minimum}")]
    UnsupportedVersion {
        provider: SourceControlProviderKind,
        host: String,
        found: String,
        minimum: &'static str,
    },

    /// 401 or 403: the credential was refused, or was needed and absent.
    #[error("{label} refused the request ({status})")]
    Unauthorized { label: &'static str, status: u16 },

    /// The token authenticates but cannot see the repository, which the host
    /// answers as 403 or 404.
    #[error(
        "You do not have access to the repository {owner}/{repo} on {host}. \
         Please check your permissions."
    )]
    RepositoryForbidden {
        host: String,
        owner: String,
        repo: String,
    },

    /// The host throttled the token.
    #[error(
        "{label} rate limit exceeded{}",
        retry_at.map_or(String::new(), |at| format!(" until {}", at.format("%H:%M UTC")))
    )]
    RateLimited {
        label: &'static str,
        retry_at: Option<chrono::DateTime<chrono::Utc>>,
    },

    /// Any other non-success answer. `body` is bounded by the driver.
    #[error("{label} API returned {status}: {body}")]
    Status {
        label: &'static str,
        status: u16,
        body: String,
    },

    /// A body larger than the caller's limit.
    #[error("{what} exceeds {limit} bytes")]
    TooLarge { what: &'static str, limit: usize },

    /// No answer: DNS, TLS, connect or timeout.
    #[error("{label} API request failed: {source}")]
    Transport {
        label: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    /// An answer whose body did not decode.
    #[error("Failed to parse {label} response: {source}")]
    Decode {
        label: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },
}

/// One entry of a repository directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub kind: DirectoryEntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryEntryKind {
    File,
    Directory,
    Symlink,
    /// A submodule, or a type this code does not read.
    Other,
}

/// A repository's branch names and the default the host reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchList {
    pub branches: Vec<String>,
    pub default_branch: Option<String>,
}

/// A repository as an organization listing reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationRepository {
    pub name: String,
    pub html_url: String,
    /// Archived or disabled.
    pub archived: bool,
    pub owner_login: Option<String>,
    pub default_branch: Option<String>,
    pub description: Option<String>,
}

/// Every repository an account owns, as far as the credential can list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationListing {
    pub repositories: Vec<OrganizationRepository>,
    /// `false` when only the public repositories could be listed, so one left
    /// out is not proof it is gone.
    pub complete: bool,
}

/// The `sourceControl` facet: a provider's repository reads.
///
/// `token` is presented under the provider's own scheme; `None` reads
/// anonymously.
///
/// arch-allow(port-admission): consumers reach it through a `SourceControlDriver` field, not by name.
#[async_trait]
pub trait SourceControl: Send + Sync {
    /// Whether the repository answers at all: `false` on a 404, which is how a
    /// host answers a private repository `token` cannot read.
    async fn repository_readable(
        &self,
        repo: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<bool, SourceControlError>;

    /// The entries of the directory at `path`, or `None` when it is absent.
    async fn list_directory(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        git_ref: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SourceControlError>;

    /// The target of the symlink at `path`, or `None` when the entry is
    /// absent or names no target.
    async fn symlink_target(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError>;

    /// The file at `path` as text, or `None` when it is absent.
    async fn read_file(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        git_ref: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError>;

    /// The commit SHA `branch` points at, the default branch when `None`,
    /// trimmed and possibly empty.
    async fn branch_head(
        &self,
        repo: &SourceControlRepo,
        branch: Option<&str>,
        token: Option<&str>,
    ) -> Result<String, SourceControlError>;

    /// The repository at `version` as the host's gzip tarball, every entry
    /// under one top-level directory; `None` on a 404. Fails with
    /// [`SourceControlError::TooLarge`] past `max_bytes`.
    async fn archive(
        &self,
        repo: &SourceControlRepo,
        version: &str,
        token: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, SourceControlError>;

    /// Every branch, read to the last page.
    async fn list_branches(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<BranchList, SourceControlError>;

    /// `Ok` when `token` can read the repository.
    async fn check_access(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<(), SourceControlError>;

    /// Every repository `owner` holds, an organization or a user.
    async fn list_owner_repositories(
        &self,
        owner: &str,
        token: &str,
    ) -> Result<OrganizationListing, SourceControlError>;

    /// One repository as a listing would report it, `None` on a 404. A host
    /// that follows renames answers with the new name.
    async fn owner_repository(
        &self,
        owner: &str,
        name: &str,
        token: &str,
    ) -> Result<Option<OrganizationRepository>, SourceControlError>;
}

/// The `credentials` facet: which credential a repository is read and written
/// with.
///
/// arch-allow(port-admission): consumers reach it through a `SourceControlDriver` field, not by name.
#[cfg_attr(feature = "test-support", mockall::automock)]
#[async_trait]
pub trait ProviderCredentials: Send + Sync {
    /// The account or instance whose credential `repo` is accessed with.
    fn account(&self, repo: &SourceControlRepo) -> SourceControlAccount;

    /// The token `actor` presents for `repo`: their own, or the deployment's
    /// App or bot for that repository.
    async fn token(
        &self,
        actor: &Actor,
        repo: &SourceControlRepo,
    ) -> Result<String, GitHostTokenError>;
}
