//! GitHub's [`PullRequestReviews`]: T3's pull request page over the GraphQL
//! and REST reads in `pull_request_{lookup,conversation,search,writes}`.

use std::sync::Arc;

use async_trait::async_trait;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_ports::source_control::{PullRequestReviews, SourceControlError};
use moatless_types::http::HttpTimeouts;
use moatless_types::pull_request_conversation::{
    Candidates, ChangedFile, FileContentsPair, PullRequestActivity, PullRequestArtifactPage,
    PullRequestFileStat, PullRequestLabelCandidate, PullRequestListItem, PullRequestListPage,
    PullRequestListQuery, PullRequestOverview, PullRequestPatchPage, PullRequestReviewerCandidate,
    PullRequestStatus, PullRequestWrite, ReviewThreadCommentPage,
};
use moatless_types::source_control::SourceControlRepo;
use serde::Deserialize;

use crate::api::GithubPrApi;
use crate::pull_request_lookup::ContentsScope;
use crate::pull_request_search::{Involvement, ListedPullRequest, PullRequestSearch};
use crate::read_guard::ReadGuard;
use crate::{
    pull_request_artifacts, pull_request_conversation, pull_request_lookup, pull_request_search,
    pull_request_writes,
};

const LABEL: &str = "GitHub";

/// GitHub's pull request page, as whichever token the caller resolved.
pub struct GithubPullRequestReviews {
    http: reqwest::Client,
    api_base: String,
    reads: Arc<ReadGuard>,
}

impl GithubPullRequestReviews {
    /// `api_base` is `Config::github_api_base`, as the adapter's own.
    pub fn new(api_base: impl Into<String>, timeouts: HttpTimeouts) -> Self {
        Self {
            http: crate::api::http_client(timeouts),
            api_base: api_base.into(),
            reads: Arc::default(),
        }
    }

    fn api(&self, token: &str) -> GithubPrApi {
        GithubPrApi::sharing(self.http.clone(), token, &self.api_base, self.reads.clone())
    }
}

/// An adapter failure in the facet's vocabulary. A message GitHub's reads
/// already word for the viewer stays theirs, as [`SourceControlError::Rejected`].
fn review_error(error: AdapterError) -> SourceControlError {
    match error {
        AdapterError::UpstreamCredential { .. } => SourceControlError::Rejected {
            label: LABEL,
            message: "Connect a GitHub account to resolve pull requests.".to_string(),
        },
        AdapterError::Shared(SharedAdapterError::AdapterApi(message)) => {
            SourceControlError::Rejected {
                label: LABEL,
                message,
            }
        }
        AdapterError::Shared(SharedAdapterError::RateLimited { retry_at, .. }) => {
            SourceControlError::RateLimited {
                label: LABEL,
                retry_at,
            }
        }
        other => SourceControlError::Transport {
            label: LABEL,
            source: Box::new(other),
        },
    }
}

fn owner_repo(repo: &SourceControlRepo) -> (&str, &str) {
    (repo.owner(), repo.name())
}

#[async_trait]
impl PullRequestReviews for GithubPullRequestReviews {
    async fn viewer_login(&self, token: &str) -> Result<Option<String>, SourceControlError> {
        #[derive(Deserialize)]
        struct Data {
            viewer: Viewer,
        }
        #[derive(Deserialize)]
        struct Viewer {
            login: String,
        }
        let data = self
            .api(token)
            .graphql("query { viewer { login } }", serde_json::json!({}))
            .await
            .map_err(review_error)?;
        let data: Data =
            serde_json::from_value(data).map_err(|source| SourceControlError::Decode {
                label: LABEL,
                source: Box::new(source),
            })?;
        Ok(Some(data.viewer.login).filter(|login| !login.trim().is_empty()))
    }

    fn expire_reads(&self, repo: &SourceControlRepo, number: u64) {
        let (owner, name) = owner_repo(repo);
        self.reads.expire(owner, name, number);
    }

    async fn list(
        &self,
        repo: &SourceControlRepo,
        query: &PullRequestListQuery,
        limit: u32,
        cursor: Option<&str>,
        token: &str,
    ) -> Result<PullRequestListPage, SourceControlError> {
        let api = self.api(token);
        let (owner, name) = owner_repo(repo);
        let search = PullRequestSearch {
            state: query.state.clone(),
            involvement: match (query.involvement.as_deref(), query.viewer_login.clone()) {
                (Some("authored"), Some(login)) => Some(Involvement::Authored(login)),
                (Some("reviewing"), Some(login)) => Some(Involvement::ReviewRequested(login)),
                _ => None,
            },
            text: query.text.clone(),
            draft: query.draft.clone(),
            review: query.review.clone(),
            checks: query.checks.clone(),
            labels: query.labels.clone(),
            excluded_labels: query.excluded_labels.clone(),
            author: query.author.clone(),
        };
        let mut page = PullRequestListPage {
            next_cursor: cursor.map(str::to_string),
            ..Default::default()
        };
        // A first read has no cursor; later ones stop when the host runs out.
        let mut first = true;
        let filled =
            |page: &PullRequestListPage| u32::try_from(page.items.len()).unwrap_or(u32::MAX);
        while filled(&page) < limit && (first || page.next_cursor.is_some()) {
            first = false;
            let want = (limit - filled(&page)).min(pull_request_search::MAX_PAGE_SIZE);
            let found = pull_request_search::search_pull_requests(
                &api,
                owner,
                name,
                &search,
                want,
                page.next_cursor.as_deref(),
            )
            .await
            .map_err(review_error)?;
            page.items.extend(found.items.into_iter().map(list_item));
            page.next_cursor = found.next_cursor;
        }
        Ok(page)
    }

    async fn overview(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestOverview, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_lookup::pull_request_overview(&self.api(token), owner, name, number)
            .await
            .map_err(review_error)
    }

    async fn patch_page(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
        token: &str,
    ) -> Result<PullRequestPatchPage, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_lookup::pull_request_patch_page(&self.api(token), owner, name, number, page)
            .await
            .map_err(review_error)
    }

    async fn commit_patch_page(
        &self,
        repo: &SourceControlRepo,
        sha: &str,
        page: u32,
        token: &str,
    ) -> Result<PullRequestPatchPage, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_lookup::commit_patch_page(&self.api(token), owner, name, sha, page)
            .await
            .map_err(review_error)
    }

    async fn activity(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestActivity, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_conversation::pull_request_activity(&self.api(token), owner, name, number)
            .await
            .map_err(review_error)
    }

    async fn thread_comments(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        thread_id: &str,
        cursor: Option<&str>,
        token: &str,
    ) -> Result<ReviewThreadCommentPage, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_conversation::review_thread_comments(
            &self.api(token),
            owner,
            name,
            number,
            thread_id,
            cursor,
        )
        .await
        .map_err(review_error)
    }

    async fn status(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestStatus, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_conversation::pull_request_status(&self.api(token), owner, name, number)
            .await
            .map_err(review_error)
    }

    async fn write(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        write: &PullRequestWrite,
        token: &str,
    ) -> Result<(), SourceControlError> {
        let (owner, name) = owner_repo(repo);
        let written =
            pull_request_writes::write_pull_request(&self.api(token), owner, name, number, write)
                .await;
        // A write that failed may still have been made, as when its answer is lost.
        self.reads.expire(owner, name, number);
        written.map_err(review_error)
    }

    async fn label_candidates(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Candidates<PullRequestLabelCandidate>, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_writes::label_candidates(&self.api(token), owner, name, number)
            .await
            .map_err(review_error)
    }

    async fn reviewer_candidates(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        query: Option<&str>,
        token: &str,
    ) -> Result<Candidates<PullRequestReviewerCandidate>, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_writes::reviewer_candidates(&self.api(token), owner, name, number, query)
            .await
            .map_err(review_error)
    }

    async fn file_stats(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Option<Vec<PullRequestFileStat>>, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_lookup::pull_request_file_stats(&self.api(token), owner, name, number)
            .await
            .map_err(review_error)
    }

    async fn file_contents(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        file: &ChangedFile<'_>,
        token: &str,
    ) -> Result<FileContentsPair, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_lookup::file_contents(
            &self.api(token),
            owner,
            name,
            match file.commit {
                Some(sha) => ContentsScope::Commit(sha),
                None => ContentsScope::PullRequest(number),
            },
            file.change,
            file.old_path,
            file.new_path,
        )
        .await
        .map_err(review_error)
    }

    async fn artifacts(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        page: u32,
        head_sha: Option<&str>,
        token: &str,
    ) -> Result<PullRequestArtifactPage, SourceControlError> {
        let (owner, name) = owner_repo(repo);
        pull_request_artifacts::pull_request_artifacts(
            &self.api(token),
            owner,
            name,
            number,
            page,
            head_sha,
        )
        .await
        .map_err(review_error)
    }
}

fn list_item(pr: ListedPullRequest) -> PullRequestListItem {
    PullRequestListItem {
        number: pr.number,
        title: pr.title,
        url: pr.url,
        author_login: pr.author_login,
        author_avatar_url: pr.author_avatar_url,
        author_is_bot: pr.author_is_bot,
        head_ref: pr.head_ref,
        base_ref: pr.base_ref,
        state: pr.state,
        is_draft: pr.is_draft,
        mergeability: pr.mergeability,
        additions: pr.additions,
        deletions: pr.deletions,
        created_at: pr.created_at,
        updated_at: pr.updated_at,
        labels: pr.labels,
        review_decision: pr.review_decision,
        checks_state: pr.checks_state,
        requested_reviewers: pr.requested_reviewers,
    }
}
