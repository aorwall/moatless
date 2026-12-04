use async_trait::async_trait;
use moatless_types::access_control::Actor;
use moatless_types::source_control::{
    SourceControlAccount, SourceControlProviderKind, SourceControlRepo,
};

use moatless_types::attribution::Attribution;
use moatless_types::store::StoreError;

use crate::identity::{AppWriteToken, GitHostTokenError, GitIdentity};

use super::events::InlineComment;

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

    /// The host refused, in words meant for the person who asked.
    #[error("{message}")]
    Rejected {
        label: &'static str,
        message: String,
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

    /// The branch the host reports as the repository's default, `None` when
    /// the repository is absent or names none.
    async fn default_branch(
        &self,
        repo: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError>;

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

/// Where a pull request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

impl PullRequestState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
        }
    }
}

/// A pull request as its provider reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub state: PullRequestState,
    pub draft: bool,
    /// The browser URL the host reports.
    pub html_url: String,
    pub head_ref: String,
    pub base_ref: String,
    /// The author's login.
    pub author: Option<String>,
}

/// What opening a pull request takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPullRequest {
    pub title: String,
    pub body: String,
    /// A branch of the same repository.
    pub head: String,
    pub base: String,
    /// Refused as [`SourceControlError::Unsupported`] where the definition
    /// says `draft` is not served.
    pub draft: bool,
}

/// The fields an edit replaces; `None` keeps the current value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullRequestEdit {
    pub title: Option<String>,
    pub body: Option<String>,
    pub base: Option<String>,
}

/// A comment a provider stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedComment {
    pub id: u64,
    pub html_url: String,
}

/// The `pullRequests` facet, named after T3's `PullRequestProviderApi`: the
/// pull requests of one host's repositories, written as `token`.
///
/// arch-allow(port-admission): consumers reach it through a `SourceControlDriver` field, not by name.
#[async_trait]
pub trait PullRequests: Send + Sync {
    /// Open `pull_request`. A head that already has one open fails with the
    /// host's own status; [`Self::list_by_head`] finds that one.
    async fn create(
        &self,
        repo: &SourceControlRepo,
        pull_request: &NewPullRequest,
        token: &str,
    ) -> Result<PullRequest, SourceControlError>;

    /// The pull request `number`, `None` when the host answers 404.
    async fn get(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: Option<&str>,
    ) -> Result<Option<PullRequest>, SourceControlError>;

    /// The open pull requests whose head is `head`, a branch of `repo` itself,
    /// newest first.
    async fn list_by_head(
        &self,
        repo: &SourceControlRepo,
        head: &str,
        token: &str,
    ) -> Result<Vec<PullRequest>, SourceControlError>;

    /// Replace the fields `edit` names.
    async fn edit(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        edit: &PullRequestEdit,
        token: &str,
    ) -> Result<PullRequest, SourceControlError>;

    /// Post a top-level comment on the pull request's conversation.
    async fn comment(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        body: &str,
        token: &str,
    ) -> Result<PostedComment, SourceControlError>;

    /// Comment on one line of the pull request's diff, as a review of its own.
    async fn review_comment(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        comment: &NewInlineComment,
        token: &str,
    ) -> Result<PostedInlineComment, SourceControlError>;

    /// The inline comment `comment_id`, of review `review_id` where the
    /// provider groups them so; `None` when the host answers 404.
    async fn inline_comment(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        review_id: Option<u64>,
        comment_id: u64,
        token: &str,
    ) -> Result<Option<InlineComment>, SourceControlError>;

    /// Add the reaction `content` (`eyes`, `+1`, …) to `target`.
    async fn react(
        &self,
        repo: &SourceControlRepo,
        target: ReactionTarget,
        content: &str,
        token: &str,
    ) -> Result<(), SourceControlError>;

    /// What the pull request looks like to a watcher, cheaply enough to read
    /// on a cadence; `None` when the host answers 404.
    async fn watch_fingerprint(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Option<WatchFingerprint>, SourceControlError>;
}

/// An inline comment to post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewInlineComment {
    pub path: String,
    /// The line in the new file.
    pub line: u64,
    pub body: String,
}

/// An inline comment a provider stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedInlineComment {
    pub id: u64,
    /// The review the provider filed it under, where it groups them so.
    pub review_id: Option<u64>,
}

/// What a reaction is added to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactionTarget {
    PullRequest(u64),
    /// A top-level conversation comment.
    Comment(u64),
    InlineComment(u64),
}

/// A pull request's watch fingerprint, after T3's
/// `ProviderChangeRequestWatchFingerprint`: when either half changes, something
/// a watcher hears about has happened.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WatchFingerprint {
    /// State, mergeability and head.
    pub status: String,
    /// Comment and review counts and their newest edit.
    pub remarks: String,
}

/// The `credentials` facet: which credential a repository is read and written
/// with, and whom a write names, following `CONTEXT.md` "Bot user".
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

    /// The App's or instance bot's token every write a Task makes to `repo`
    /// is sent with, capped by its driver's role there. `Ok(None)` means write
    /// with [`Self::token`]: no App sign-in or bot here, a run-as acting for a
    /// person, the bot itself, or a failed lookup. `Forbidden` is a driver
    /// below write access, whose own token could not write either.
    async fn write_token(
        &self,
        _actor: &Actor,
        _repo: &SourceControlRepo,
    ) -> Result<Option<AppWriteToken>, GitHostTokenError> {
        Ok(None)
    }

    /// The git author of commits `actor` pushes to `repo` with
    /// [`Self::write_token`]; `Ok(None)` when that push goes out with
    /// `actor`'s own token.
    async fn commit_author(
        &self,
        _actor: &Actor,
        _repo: &SourceControlRepo,
    ) -> Result<Option<GitIdentity>, GitHostTokenError> {
        Ok(None)
    }

    /// The first person `attribution` credits who has an account of their own
    /// on this host, as `(user_id, login)`: whom a write names as the human
    /// behind it.
    async fn credited_login(
        &self,
        _attribution: &Attribution,
    ) -> Result<Option<(String, String)>, StoreError> {
        Ok(None)
    }

    /// `login`'s profile as a Markdown link, which notifies nobody the way a
    /// bare `@login` would.
    fn profile_link(&self, login: &str) -> String;

    /// The address this host links to `user_id`'s account whatever emails
    /// they verified, for a co-author trailer; `Ok(None)` when they have no
    /// account here.
    async fn co_author_email(&self, _user_id: &str) -> Result<Option<String>, StoreError> {
        Ok(None)
    }
}
