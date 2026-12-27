//! [`PullRequestReviewSource`] for [`AppStateBoundPullRequests`]: a pull
//! request read from, and written to, its host's source control driver.

use super::pull_requests::AppStateBoundPullRequests;
use async_trait::async_trait;
use moatless_ports::identity::GitHostTokenError;
use moatless_ports::source_control::{PullRequestReviews, SourceControlError};
use moatless_t3code::ports::{
    ChangedFile, PullRequestError, PullRequestListPage, PullRequestListQuery, PullRequestOverview,
    PullRequestPatchPage, PullRequestReviewSource,
};
use moatless_types::access_control::Actor;
use moatless_types::access_control::ScopeContext;
use moatless_types::pull_request_conversation::{
    Candidates, FileContentsPair, PullRequestActivity, PullRequestArtifactPage,
    PullRequestFileStat, PullRequestLabelCandidate, PullRequestReviewerCandidate,
    PullRequestStatus, PullRequestWrite, ReviewThreadCommentPage,
};
use moatless_types::source_control::{Definition, SourceControlRepo};
use std::sync::Arc;

#[async_trait]
impl PullRequestReviewSource for AppStateBoundPullRequests {
    async fn project_repositories(
        &self,
        viewer: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<SourceControlRepo>, PullRequestError> {
        let repository_ids = self
            .0
            .workspaces
            .readable_repositories(viewer, workspace_id)
            .await
            .map_err(store_error)?;
        self.served_repositories(viewer, repository_ids).await
    }

    async fn task_repositories(
        &self,
        viewer: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<SourceControlRepo>, PullRequestError> {
        let repository_ids = self
            .0
            .task_repositories
            .readable_in_workspace(viewer, workspace_id)
            .await
            .map_err(store_error)?;
        self.served_repositories(viewer, repository_ids).await
    }

    async fn definition(&self, repo: &SourceControlRepo) -> Result<Definition, PullRequestError> {
        Ok(self
            .0
            .source_control
            .for_repo(repo)
            .await
            .map_err(review_error)?
            .definition
            .clone())
    }

    async fn viewer_login(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
    ) -> Result<Option<String>, PullRequestError> {
        let (reviews, token) = match self.reviews(viewer, repo).await {
            Ok(reached) => reached,
            Err(PullRequestError::Unavailable(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        reviews.viewer_login(&token).await.map_err(review_error)
    }

    async fn expire_reads(
        &self,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<(), PullRequestError> {
        let driver = self
            .0
            .source_control
            .for_repo(repo)
            .await
            .map_err(review_error)?;
        if let Some(reviews) = &driver.pull_request_reviews {
            reviews.expire_reads(repo, number);
        }
        Ok(())
    }

    async fn list(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        query: &PullRequestListQuery,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<PullRequestListPage, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .list(repo, query, limit, cursor, &token)
            .await
            .map_err(review_error)
    }

    async fn overview(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<PullRequestOverview, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .overview(repo, number, &token)
            .await
            .map_err(review_error)
    }

    async fn patch_page(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
    ) -> Result<PullRequestPatchPage, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .patch_page(repo, number, page, &token)
            .await
            .map_err(review_error)
    }

    async fn commit_patch_page(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        sha: &str,
        page: u32,
    ) -> Result<PullRequestPatchPage, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .commit_patch_page(repo, sha, page, &token)
            .await
            .map_err(review_error)
    }

    async fn activity(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<PullRequestActivity, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .activity(repo, number, &token)
            .await
            .map_err(review_error)
    }

    async fn thread_comments(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        thread_id: &str,
        cursor: Option<&str>,
    ) -> Result<ReviewThreadCommentPage, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .thread_comments(repo, number, thread_id, cursor, &token)
            .await
            .map_err(review_error)
    }

    async fn status(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<PullRequestStatus, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .status(repo, number, &token)
            .await
            .map_err(review_error)
    }

    async fn write(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        write: &PullRequestWrite,
    ) -> Result<(), PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .write(repo, number, write, &token)
            .await
            .map_err(review_error)
    }

    async fn label_candidates(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<Candidates<PullRequestLabelCandidate>, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .label_candidates(repo, number, &token)
            .await
            .map_err(review_error)
    }

    async fn reviewer_candidates(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        query: Option<&str>,
    ) -> Result<Candidates<PullRequestReviewerCandidate>, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .reviewer_candidates(repo, number, query, &token)
            .await
            .map_err(review_error)
    }

    async fn file_stats(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
    ) -> Result<Option<Vec<PullRequestFileStat>>, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .file_stats(repo, number, &token)
            .await
            .map_err(review_error)
    }

    async fn file_contents(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        file: &ChangedFile<'_>,
    ) -> Result<FileContentsPair, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .file_contents(repo, number, file, &token)
            .await
            .map_err(review_error)
    }

    async fn artifacts(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
        head_sha: Option<&str>,
    ) -> Result<PullRequestArtifactPage, PullRequestError> {
        let (reviews, token) = self.reviews(viewer, repo).await?;
        reviews
            .artifacts(repo, number, page, head_sha, &token)
            .await
            .map_err(review_error)
    }
}

impl AppStateBoundPullRequests {
    /// `repo`'s pull request page, and the viewer's own token for its host.
    ///
    /// The actor names no Workspace deliberately: a Workspace's pinned
    /// credential would make every read and write as the account it names
    /// rather than the viewer.
    pub(super) async fn reviews(
        &self,
        viewer: &ScopeContext,
        repo: &SourceControlRepo,
    ) -> Result<(Arc<dyn PullRequestReviews>, String), PullRequestError> {
        let driver = self
            .0
            .source_control
            .for_repo(repo)
            .await
            .map_err(review_error)?;
        let reviews = driver.pull_request_reviews.clone().ok_or_else(|| {
            PullRequestError::Unavailable(format!(
                "{} pull requests cannot be read here.",
                driver.definition.label
            ))
        })?;
        let token = driver
            .credentials
            .token(&Actor::of(&viewer.user_id), repo)
            .await
            .map_err(token_error)?;
        Ok((reviews, token))
    }

    /// The repositories `repository_ids` name that the viewer can be shown,
    /// whose host serves the pull request page. A host that cannot be reached
    /// now keeps its repositories, so reading one reports why.
    async fn served_repositories(
        &self,
        viewer: &ScopeContext,
        repository_ids: Vec<String>,
    ) -> Result<Vec<SourceControlRepo>, PullRequestError> {
        let mut repositories = Vec::new();
        // Read as the viewer, so a Task never reveals a repository its reader
        // could not see on its own.
        for id in repository_ids {
            let Some(repo) = self
                .0
                .repositories
                .find_by_id(&id, viewer)
                .await
                .map_err(store_error)?
                .and_then(|repository| repository.remote?.host_repo)
            else {
                continue;
            };
            let served = match self.0.source_control.for_repo(&repo).await {
                Ok(driver) => driver.pull_request_reviews.is_some(),
                Err(SourceControlError::Unsupported { .. }) => false,
                Err(error) => {
                    tracing::warn!(%error, host = repo.host(), "Source control driver unavailable");
                    true
                }
            };
            if served {
                repositories.push(repo);
            }
        }
        Ok(repositories)
    }
}

fn store_error(error: sqlx::Error) -> PullRequestError {
    PullRequestError::Failed(error.to_string())
}

/// A token that could not be resolved, in words the viewer can act on: it
/// already tells "has not connected" from "cannot reach this repository"
/// from "broken", which have three different remedies.
fn token_error(error: GitHostTokenError) -> PullRequestError {
    match error {
        GitHostTokenError::Store(e) => PullRequestError::Failed(e.to_string()),
        // `Forbidden` displays without its source, which carries what to do.
        forbidden @ GitHostTokenError::Forbidden { .. } => {
            PullRequestError::Unavailable(match std::error::Error::source(&forbidden) {
                Some(reason) => format!("{forbidden}: {reason}"),
                None => forbidden.to_string(),
            })
        }
        other => PullRequestError::Unavailable(other.to_string()),
    }
}

/// A driver failure, mapped to what the pull request page is told.
///
/// A missing pull request is `NotFound`; a refusal, an unsupported operation
/// or a spent quota surfaces to the viewer; a transport or decode failure is
/// a generic, logged failure.
pub(super) fn review_error(error: SourceControlError) -> PullRequestError {
    match error {
        SourceControlError::Status { status: 404, .. } => PullRequestError::NotFound,
        SourceControlError::Rejected { message, .. } => PullRequestError::Unavailable(message),
        SourceControlError::RateLimited { label, retry_at } => {
            let when = retry_at.map_or_else(
                || "shortly".to_string(),
                |at| format!("after {} UTC", at.format("%H:%M")),
            );
            PullRequestError::Unavailable(format!(
                "{label}'s API rate limit for this account is spent; try again {when}."
            ))
        }
        SourceControlError::Unauthorized { label, status: 403 } => PullRequestError::Unavailable(
            format!("{label} does not allow your account to do this."),
        ),
        SourceControlError::Unauthorized { label, .. } => PullRequestError::Unavailable(format!(
            "{label} refused your credential; reconnect your account in Settings → Version control."
        )),
        error @ (SourceControlError::Status { .. }
        | SourceControlError::RepositoryForbidden { .. }
        | SourceControlError::Unsupported { .. }
        | SourceControlError::UnsupportedVersion { .. }) => {
            PullRequestError::Unavailable(error.to_string())
        }
        other => PullRequestError::Failed(other.to_string()),
    }
}
