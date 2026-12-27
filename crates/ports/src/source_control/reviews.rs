//! The pull request page's half of the `pullRequests` facet.

use async_trait::async_trait;
use moatless_types::pull_request_conversation::{
    Candidates, ChangedFile, FileContentsPair, PullRequestActivity, PullRequestArtifactPage,
    PullRequestFileStat, PullRequestLabelCandidate, PullRequestListPage, PullRequestListQuery,
    PullRequestOverview, PullRequestPatchPage, PullRequestReviewerCandidate, PullRequestStatus,
    PullRequestWrite, ReviewThreadCommentPage,
};
use moatless_types::source_control::SourceControlRepo;

use super::SourceControlError;

/// T3's pull request page on one host, as `token`. A pull request the host
/// does not show answers a 404 [`SourceControlError::Status`]; a write it has
/// no endpoint for, [`SourceControlError::Unsupported`].
///
/// arch-allow(port-admission): consumers reach it through a `SourceControlDriver` field, not by name.
#[async_trait]
pub trait PullRequestReviews: Send + Sync {
    /// The login `token` belongs to; `None` when the host will not say.
    async fn viewer_login(&self, token: &str) -> Result<Option<String>, SourceControlError>;

    /// Have the next read of the pull request ask the host, whichever token
    /// makes it, rather than answer from an earlier read.
    fn expire_reads(&self, repo: &SourceControlRepo, number: u64);

    /// Up to `limit` of `repo`'s pull requests matching `query`, from `cursor`
    /// on.
    async fn list(
        &self,
        repo: &SourceControlRepo,
        query: &PullRequestListQuery,
        limit: u32,
        cursor: Option<&str>,
        token: &str,
    ) -> Result<PullRequestListPage, SourceControlError>;

    async fn overview(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestOverview, SourceControlError>;

    /// Page `page` (from 1) of the change.
    async fn patch_page(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
        token: &str,
    ) -> Result<PullRequestPatchPage, SourceControlError>;

    /// Page `page` (from 1) of commit `sha`'s own change.
    async fn commit_patch_page(
        &self,
        repo: &SourceControlRepo,
        sha: &str,
        page: u32,
        token: &str,
    ) -> Result<PullRequestPatchPage, SourceControlError>;

    /// The conversation, the people on its review and its commits.
    async fn activity(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestActivity, SourceControlError>;

    /// The page after `cursor` of one review thread's comments. Fails unless
    /// the thread is on `number`.
    async fn thread_comments(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        thread_id: &str,
        cursor: Option<&str>,
        token: &str,
    ) -> Result<ReviewThreadCommentPage, SourceControlError>;

    /// Labels, requested reviewers, the head commit's checks and the viewer's
    /// rights.
    async fn status(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestStatus, SourceControlError>;

    async fn write(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        write: &PullRequestWrite,
        token: &str,
    ) -> Result<(), SourceControlError>;

    /// The repository's labels, marked with whether the pull request carries
    /// each.
    async fn label_candidates(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Candidates<PullRequestLabelCandidate>, SourceControlError>;

    /// Who could review the pull request, matching `query` where the
    /// definition's `reviewer_search` says the host can search.
    async fn reviewer_candidates(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        query: Option<&str>,
        token: &str,
    ) -> Result<Candidates<PullRequestReviewerCandidate>, SourceControlError>;

    /// Each changed file's line counts; `None` when there are too many to
    /// read.
    async fn file_stats(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Option<Vec<PullRequestFileStat>>, SourceControlError>;

    /// One changed file of the pull request, or of `file.commit`, before and
    /// after the change.
    async fn file_contents(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        file: &ChangedFile<'_>,
        token: &str,
    ) -> Result<FileContentsPair, SourceControlError>;

    /// Page `page` (from 1) of the pages the host keeps with the pull request,
    /// only those made for `head_sha` when it is given.
    async fn artifacts(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
        head_sha: Option<&str>,
        token: &str,
    ) -> Result<PullRequestArtifactPage, SourceControlError>;
}
