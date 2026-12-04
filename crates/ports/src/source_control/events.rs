//! The `events` facet: a provider's webhooks verified and read as
//! [`PullRequestEvent`]s, and the reads that find an event a webhook missed.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use moatless_types::source_control::{PullRequestRef, SourceControlRepo};

use super::SourceControlError;

/// One webhook request as it arrived.
#[derive(Debug, Clone, Default)]
pub struct WebhookRequest {
    /// Header names lower-cased, one value each.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl WebhookRequest {
    /// The value of header `name`, given in lower case; `None` when absent or
    /// empty.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }
}

/// A webhook whose signature, host and identity have been checked.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct VerifiedDelivery {
    /// The provider's id for this delivery, which a redelivery repeats.
    pub delivery_id: String,
    /// The specific event, as the provider names it.
    pub event_type: String,
    /// `owner/name` of the repository it happened in, where the payload names
    /// one. Absent from a record admitted before it was read.
    #[serde(default)]
    pub repository: Option<String>,
    pub payload: serde_json::Value,
}

/// Why a webhook was refused before anything in it was trusted.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WebhookRejection {
    #[error("missing {0} header")]
    MissingHeader(&'static str),
    #[error("webhook signature does not match")]
    BadSignature,
    #[error("webhook body is not JSON: {0}")]
    InvalidJson(String),
    /// The payload's repository lives on another host than the route named.
    #[error("webhook for {found} arrived on the route of {expected}")]
    HostMismatch { expected: String, found: String },
}

/// What a review concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
}

/// A comment on one line of a pull request's diff.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InlineComment {
    pub id: u64,
    /// The review it was submitted in, where the provider groups them so.
    pub review_id: Option<u64>,
    pub path: String,
    /// The line in the new file, `None` for a comment on a removed line.
    pub line: Option<u64>,
    pub start_line: Option<u64>,
    pub body: String,
    pub html_url: String,
    /// The thread's earlier comment it answers, where the provider has
    /// threads.
    pub in_reply_to: Option<u64>,
    pub created_at: Option<DateTime<Utc>>,
}

/// A top-level comment on a pull request's conversation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationComment {
    pub id: u64,
    pub body: String,
    pub html_url: String,
    pub created_at: Option<DateTime<Utc>>,
}

/// A submitted review's verdict and summary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Review {
    /// `None` when the provider's webhook named no review the driver could
    /// find, such as Forgejo's without a token to look it up.
    pub id: Option<u64>,
    pub state: ReviewState,
    pub body: String,
    pub html_url: String,
    pub submitted_at: Option<DateTime<Utc>>,
}

/// What happened to a pull request.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PullRequestEventKind {
    Opened {
        body: String,
        head_ref: String,
        base_ref: String,
    },
    Reopened,
    /// New commits on the head branch.
    Synchronized {
        head_sha: String,
    },
    Closed {
        merged: bool,
    },
    Comment(ConversationComment),
    Review(Review),
    InlineComment(InlineComment),
    /// The head no longer merges into the base.
    MergeConflict {
        head_sha: String,
    },
    CiRun(CiRun),
}

/// A CI run or commit status that finished on the pull request's head, or on
/// its base branch after it merged.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CiRun {
    /// The provider's id for the run or status, unique per host.
    pub id: u64,
    /// The workflow, or the status's context.
    pub name: String,
    /// The provider's word for the outcome, such as `success` or `failure`.
    pub conclusion: String,
    pub head_sha: String,
    pub html_url: String,
    /// Ran on the base branch after the pull request merged into it.
    pub post_merge: bool,
}

/// Something a webhook reports about a repository rather than a pull
/// request, which the backend records on the delivering connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepositoryEvent {
    /// The default branch moved to `head_sha`.
    DefaultBranchPushed {
        repo: SourceControlRepo,
        head_sha: String,
    },
    /// The repository was created, renamed, transferred, deleted or otherwise
    /// changed; `action` is the provider's word for it.
    Changed {
        repo: SourceControlRepo,
        action: String,
    },
}

/// One thing that happened on a pull request, in no provider's shape.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestEvent {
    pub pull_request: PullRequestRef,
    /// The login that caused it.
    pub sender: String,
    /// The pull request author's login.
    pub author: Option<String>,
    pub title: String,
    pub html_url: String,
    pub activity: PullRequestEventKind,
}

/// What a webhook is installed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookTarget {
    Organization(String),
    Repository(SourceControlRepo),
}

/// A webhook a provider holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledHook {
    pub id: u64,
    pub url: String,
    pub active: bool,
    /// `false` when it lacks an event this host's hooks are installed with.
    pub current: bool,
}

/// The `events` facet: one host's webhooks, read as [`PullRequestEvent`]s.
///
/// arch-allow(port-admission): consumers reach it through a `SourceControlDriver` field, not by name.
#[async_trait]
pub trait PullRequestEvents: Send + Sync {
    /// Check `request` against `secret` and this host before any of it is
    /// read.
    fn verify(
        &self,
        request: &WebhookRequest,
        secret: &str,
    ) -> Result<VerifiedDelivery, WebhookRejection>;

    /// The pull request events `delivery` reports, reading what its payload
    /// leaves out as `token`. Empty for an event no pull request handler reads.
    async fn normalize(
        &self,
        delivery: &VerifiedDelivery,
        token: Option<&str>,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError>;

    /// The repository event `delivery` reports, read from its payload alone;
    /// `None` for a pull request event or one nothing records.
    fn repository_event(&self, _delivery: &VerifiedDelivery) -> Option<RepositoryEvent> {
        None
    }

    /// The comments, reviews and finished commit statuses made on
    /// `pull_request` after `since`, oldest first, for an event a webhook
    /// never delivered.
    async fn since(
        &self,
        pull_request: &PullRequestRef,
        since: DateTime<Utc>,
        token: &str,
    ) -> Result<Vec<PullRequestEvent>, SourceControlError>;

    /// The webhooks `target` holds.
    async fn hooks(
        &self,
        target: &HookTarget,
        token: &str,
    ) -> Result<Vec<InstalledHook>, SourceControlError>;

    /// Install a webhook on `target` delivering every pull request event to
    /// `url`, signed with `secret`.
    async fn install_hook(
        &self,
        target: &HookTarget,
        url: &str,
        secret: &str,
        token: &str,
    ) -> Result<InstalledHook, SourceControlError>;

    /// Delete the webhook `id` from `target`; a hook already gone is `Ok`.
    async fn delete_hook(
        &self,
        target: &HookTarget,
        id: u64,
        token: &str,
    ) -> Result<(), SourceControlError>;
}
