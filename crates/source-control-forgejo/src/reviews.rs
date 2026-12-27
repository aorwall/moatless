//! Forgejo's [`PullRequestReviews`], ported from T3 Code's
//! `ForgejoPullRequestProvider.ts` over REST: what Forgejo has no endpoint for
//! (thread replies and resolution, drafts, branch deletion) answers
//! [`SourceControlError::Unsupported`], as its definition says.

use std::collections::HashSet;

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use moatless_ports::source_control::{PullRequestReviews, SourceControlError};
use moatless_source_control::rest::Method;
use moatless_types::pull_request_conversation::{
    Candidates, ChangedFile, DiffSide, FileChangeType, FileContentsPair, MergeMethod,
    PullRequestAction, PullRequestActivity, PullRequestActor, PullRequestArtifactPage,
    PullRequestFileStat, PullRequestLabel, PullRequestLabelCandidate, PullRequestListPage,
    PullRequestListQuery, PullRequestOverview, PullRequestPatchPage, PullRequestReaction,
    PullRequestRemark, PullRequestRemarkKind, PullRequestReviewerCandidate, PullRequestStatus,
    PullRequestViewerRights, PullRequestWrite, ReviewThreadCommentPage, ReviewVerdict, moved_head,
};
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};
use serde_json::json;

use crate::checks::{checks, mark_required};
use crate::client::{ForgejoClient, repo_api};
use crate::wire::{
    REACTIONS, WireChangedFile, WireComment, WireCommit, WireLabel, WirePull, WireReaction,
    WireRepository, WireReview, WireTimelineEvent, WireUser, actor, commit_entry, iso, list_item,
    lists, reactions, remark, review_comment_id, review_remark, review_thread,
};

const JSON: &str = "application/json";
/// Asked for per page; the host clamps it to its `MAX_RESPONSE_ITEMS`.
const PAGE_SIZE: usize = 50;
/// Pages a listing, timeline or label read follows at most.
const MAX_PAGES: usize = 10;
/// Listing pages one `list` call reads before handing back a cursor.
const LIST_PAGES_PER_CALL: u32 = 10;
/// Remarks and inline comments kept, as T3 keeps them.
const MAX_REMARKS: usize = 500;
/// Reaction reads in flight at once.
const CONCURRENCY: usize = 4;
/// The largest diff read; past it the page reports its files omitted.
const MAX_DIFF_BYTES: usize = 16 * 1024 * 1024;
/// The largest file version read.
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Forgejo's pull request page reads and writes, on one host.
pub struct ForgejoPullRequestReviews {
    client: ForgejoClient,
}

impl ForgejoPullRequestReviews {
    pub fn new(client: ForgejoClient) -> Self {
        Self { client }
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        token: &str,
        what: &str,
    ) -> Result<T, SourceControlError> {
        self.client
            .rest()
            .get_json(url, JSON, Some(token))
            .await?
            .ok_or_else(|| not_found(what))
    }

    async fn pages<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        token: &str,
        what: &str,
    ) -> Result<Vec<T>, SourceControlError> {
        let separator = if url.contains('?') { '&' } else { '?' };
        self.client
            .rest()
            .get_pages(
                &format!("{url}{separator}limit={PAGE_SIZE}"),
                JSON,
                Some(token),
                MAX_PAGES,
            )
            .await?
            .ok_or_else(|| not_found(what))
    }

    async fn pull(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<WirePull, SourceControlError> {
        self.get(
            &format!("{}/pulls/{number}", repo_api(repo)),
            token,
            &format!("pull request #{number}"),
        )
        .await
    }

    async fn repository(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<WireRepository, SourceControlError> {
        self.get(&repo_api(repo), token, &format!("repository {repo}"))
            .await
    }

    async fn viewer(&self, token: &str) -> Result<String, SourceControlError> {
        Ok(self
            .client
            .user(token)
            .await?
            .map_or_default(|user| user.login))
    }

    async fn send(
        &self,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
        token: &str,
        what: &str,
    ) -> Result<(), SourceControlError> {
        self.client
            .rest()
            .write_empty(method, url, JSON, token, body.as_ref())
            .await?
            .ok_or_else(|| not_found(what))
    }

    /// The repository's labels and its organization's, by name; the second
    /// half holds the organization's ids. A personal owner answers 404 and a
    /// token without the organization scope 403, so both read as none.
    async fn labels(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<(Vec<WireLabel>, HashSet<i64>), SourceControlError> {
        let own = self
            .pages::<WireLabel>(&format!("{}/labels", repo_api(repo)), token, "labels")
            .await?;
        let org_url = format!(
            "{}/api/v1/orgs/{}/labels",
            crate::client::base_url(repo.host()),
            urlencoding::encode(repo.owner())
        );
        let org = match self.pages::<WireLabel>(&org_url, token, "labels").await {
            Ok(labels) => labels,
            Err(SourceControlError::Status { status: 404, .. })
            | Err(SourceControlError::Unauthorized { .. }) => Vec::new(),
            Err(e) => return Err(e),
        };
        let org_ids = org.iter().map(|label| label.id).collect();
        let mut seen = HashSet::new();
        let labels = own
            .into_iter()
            .chain(org)
            .filter(|label| seen.insert(label.name.clone()))
            .collect();
        Ok((labels, org_ids))
    }

    async fn checks(
        &self,
        repo: &SourceControlRepo,
        pull: &WirePull,
        token: &str,
    ) -> Result<Vec<moatless_types::pull_request_conversation::PullRequestCheck>, SourceControlError>
    {
        let statuses: Vec<crate::checks::WireStatus> = if pull.head.sha.is_empty() {
            Vec::new()
        } else {
            self.pages(
                &format!(
                    "{}/statuses/{}?sort=recentupdate",
                    repo_api(repo),
                    urlencoding::encode(&pull.head.sha)
                ),
                token,
                "commit statuses",
            )
            .await?
        };
        // A token refused the branch read marks no check required; any other
        // failure fails the read, rather than letting the policy pass unchecked.
        let protection: Option<crate::checks::WireBranchProtection> = match self
            .client
            .rest()
            .get_json(
                &format!(
                    "{}/branches/{}",
                    repo_api(repo),
                    urlencoding::encode(&pull.base.ref_name)
                ),
                JSON,
                Some(token),
            )
            .await
        {
            Ok(protection) => protection,
            Err(SourceControlError::Unauthorized { .. }) => None,
            Err(error) => return Err(error),
        };
        Ok(mark_required(
            checks(&statuses, &pull.html_url),
            &protection.unwrap_or_default(),
        ))
    }

    /// Whether a merge is scheduled for when checks pass: only the timeline
    /// records it. `None` when it could not be read to its end.
    async fn auto_merge_scheduled(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Option<bool> {
        let events: Vec<WireTimelineEvent> = self
            .pages(
                &format!("{}/issues/{number}/timeline", repo_api(repo)),
                token,
                "timeline",
            )
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, number, "Forgejo auto-merge state read failed");
            })
            .ok()?;
        Some(
            events
                .iter()
                .rev()
                .find_map(|event| match event.kind.as_str() {
                    "pull_scheduled_merge" => Some(true),
                    "pull_cancel_scheduled_merge" => Some(false),
                    _ => None,
                })
                .unwrap_or(false),
        )
    }

    /// [`Self::get`] of an owned `url`, for a stream of reads.
    async fn owned_get<T: serde::de::DeserializeOwned>(
        &self,
        url: String,
        token: &str,
    ) -> Result<T, SourceControlError> {
        self.get(&url, token, "review comments").await
    }

    /// `remark` with the reactions on issue comment `reaction_id`.
    async fn with_reactions(
        &self,
        mut remark: PullRequestRemark,
        reaction_id: Option<u64>,
        api: &str,
        viewer: &str,
        token: &str,
    ) -> Result<PullRequestRemark, SourceControlError> {
        // One remark's failed read leaves it without reactions rather than
        // failing the whole timeline.
        if let Some(id) = reaction_id {
            let url = format!("{api}/issues/comments/{id}/reactions");
            match self.reactions(&url, viewer, token).await {
                Ok(reactions) => remark.reactions = reactions,
                Err(error) => tracing::warn!(%error, comment = id, "Forgejo reaction read failed"),
            }
        }
        Ok(remark)
    }

    async fn reactions(
        &self,
        url: &str,
        viewer: &str,
        token: &str,
    ) -> Result<Vec<PullRequestReaction>, SourceControlError> {
        // `Option`: Forgejo answers `null` for a subject nobody reacted to.
        let rows: Vec<WireReaction> = self
            .client
            .rest()
            .get_json::<Option<Vec<WireReaction>>>(url, JSON, Some(token))
            .await?
            .flatten()
            .unwrap_or_default();
        Ok(reactions(&rows, viewer))
    }

    async fn merge(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        method: MergeMethod,
        expected_head: Option<&str>,
        when_checks_succeed: bool,
        token: &str,
    ) -> Result<(), SourceControlError> {
        let delete_branch = self
            .repository(repo, token)
            .await?
            .default_delete_branch_after_merge
            .unwrap_or(false);
        let mut body = json!({
            "Do": match method {
                MergeMethod::Merge => "merge",
                MergeMethod::Squash => "squash",
                MergeMethod::Rebase => "rebase",
            },
            "delete_branch_after_merge": delete_branch,
        });
        // Forgejo enforces `head_commit_id` on a merge made now but arms an
        // auto-merge whatever it says, so the head is compared here too.
        if expected_head.is_some() {
            let pull = self.pull(repo, number, token).await?;
            still_at(&pull, expected_head)?;
            body["head_commit_id"] = json!(pull.head.sha);
        }
        if when_checks_succeed {
            body["merge_when_checks_succeed"] = json!(true);
        }
        let merged = self
            .send(
                Method::POST,
                &format!("{}/pulls/{number}/merge", repo_api(repo)),
                Some(body),
                token,
                &format!("pull request #{number}"),
            )
            .await;
        match merged {
            // Forgejo merges before deleting the branch, so a refused deletion
            // still merged.
            Err(error) if delete_branch && !when_checks_succeed => {
                if self.pull(repo, number, token).await?.merged {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            other => other,
        }
    }

    async fn set_labels(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        names: &[String],
        applied: bool,
        token: &str,
    ) -> Result<(), SourceControlError> {
        let (labels, _) = self.labels(repo, token).await?;
        let labels_url = format!("{}/issues/{number}/labels", repo_api(repo));
        let what = format!("pull request #{number}");
        if applied {
            let ids: Vec<i64> = labels
                .iter()
                .filter(|label| names.contains(&label.name))
                .map(|label| label.id)
                .collect();
            if ids.len() != names.len() {
                return Err(SourceControlError::Rejected {
                    label: "Forgejo",
                    message: "One or more requested labels could not be found.".to_string(),
                });
            }
            return self
                .send(
                    Method::POST,
                    &labels_url,
                    Some(json!({ "labels": ids })),
                    token,
                    &what,
                )
                .await;
        }
        // Replacing the set rather than deleting by id: Forgejo answers 422 to
        // deleting an organization label by id.
        let current = self.pull(repo, number, token).await?;
        let kept: Vec<i64> = current
            .labels
            .iter()
            .filter(|label| !names.contains(&label.name))
            .map(|label| label.id)
            .collect();
        if kept.len() == current.labels.len() {
            return Ok(());
        }
        self.send(
            Method::PUT,
            &labels_url,
            Some(json!({ "labels": kept })),
            token,
            &what,
        )
        .await
    }

    /// The issue-comment id a reaction on `subject` goes to: a review's own
    /// comment is named by its `html_url` alone.
    async fn reaction_subject(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        subject: &str,
        token: &str,
    ) -> Result<u64, SourceControlError> {
        let invalid = || SourceControlError::Rejected {
            label: "Forgejo",
            message: format!("`{subject}` is not a Forgejo comment."),
        };
        let Some(review_id) = subject.strip_prefix("review:") else {
            return subject.parse().map_err(|_| invalid());
        };
        let review_id: u64 = review_id.parse().map_err(|_| invalid())?;
        let review: WireReview = self
            .get(
                &format!("{}/pulls/{number}/reviews/{review_id}", repo_api(repo)),
                token,
                &format!("review {review_id}"),
            )
            .await?;
        review_comment_id(&review).ok_or_else(|| SourceControlError::Rejected {
            label: "Forgejo",
            message: "Forgejo did not return a comment id for this review.".to_string(),
        })
    }

    async fn diff(
        &self,
        url: &str,
        token: &str,
    ) -> Result<PullRequestPatchPage, SourceControlError> {
        match self
            .client
            .rest()
            .get_bytes(
                url,
                "text/plain",
                Some(token),
                None,
                ("diff", MAX_DIFF_BYTES),
            )
            .await
        {
            Ok(Some(bytes)) => Ok(PullRequestPatchPage {
                patch: String::from_utf8_lossy(&bytes).into_owned(),
                next_page: None,
                omitted_files: 0,
            }),
            Ok(None) => Err(not_found("diff")),
            Err(SourceControlError::TooLarge { .. }) => Ok(PullRequestPatchPage {
                patch: String::new(),
                next_page: None,
                omitted_files: 1,
            }),
            Err(e) => Err(e),
        }
    }

    /// The file at `path` in `full_name` at `git_ref`; empty when absent.
    async fn raw(
        &self,
        repo: &SourceControlRepo,
        full_name: &str,
        git_ref: &str,
        path: &str,
        token: &str,
    ) -> Result<String, SourceControlError> {
        let path = path
            .split('/')
            .map(|segment| urlencoding::encode(segment).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let url = format!(
            "{}/api/v1/repos/{full_name}/raw/{path}?ref={}",
            crate::client::base_url(repo.host()),
            urlencoding::encode(git_ref)
        );
        Ok(self
            .client
            .rest()
            .get_bytes(&url, "*/*", Some(token), None, ("file", MAX_FILE_BYTES))
            .await?
            .map_or_default(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }
}

fn not_found(what: &str) -> SourceControlError {
    SourceControlError::Status {
        label: "Forgejo",
        status: 404,
        body: format!("{what} not found"),
    }
}

/// Refuses a write the viewer made on a head `pull` has since left.
fn still_at(pull: &WirePull, expected_head: Option<&str>) -> Result<(), SourceControlError> {
    match moved_head(&pull.head.sha, expected_head) {
        Some(message) => Err(SourceControlError::Rejected {
            label: "Forgejo",
            message,
        }),
        None => Ok(()),
    }
}

fn unsupported(operation: &'static str) -> SourceControlError {
    SourceControlError::Unsupported {
        provider: SourceControlProviderKind::Forgejo,
        operation,
    }
}

#[async_trait]
impl PullRequestReviews for ForgejoPullRequestReviews {
    async fn viewer_login(&self, token: &str) -> Result<Option<String>, SourceControlError> {
        Ok(self.client.user(token).await?.map(|user| user.login))
    }

    /// Every read here asks Forgejo.
    fn expire_reads(&self, _repo: &SourceControlRepo, _number: u64) {}

    /// Forgejo has no `merged` list state, so `merged` lists closed ones and
    /// keeps the merged; the filters it cannot ask for narrow here. The cursor
    /// is `{page}:{rows of it already read}`.
    async fn list(
        &self,
        repo: &SourceControlRepo,
        query: &PullRequestListQuery,
        limit: u32,
        cursor: Option<&str>,
        token: &str,
    ) -> Result<PullRequestListPage, SourceControlError> {
        let (mut page, mut skip) = cursor
            .and_then(|cursor| cursor.split_once(':'))
            .and_then(|(page, skip)| Some((page.parse().ok()?, skip.parse().ok()?)))
            .unwrap_or((1_u32, 0_usize));
        let state = match query.state.as_str() {
            "merged" => "closed",
            "closed" => "closed",
            "all" => "all",
            _ => "open",
        };
        let mut url = format!(
            "{}/pulls?state={state}&sort=recentupdate&limit={PAGE_SIZE}",
            repo_api(repo)
        );
        if let Some(author) = &query.author {
            url.push_str("&poster=");
            url.push_str(&urlencoding::encode(author));
        }
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut items = Vec::new();
        for _ in 0..LIST_PAGES_PER_CALL {
            let rows: Vec<WirePull> = match self
                .client
                .rest()
                .get_json(&format!("{url}&page={page}"), JSON, Some(token))
                .await
            {
                Ok(Some(rows)) => rows,
                Ok(None) => return Err(not_found(&format!("repository {repo}"))),
                // A `poster` naming no account is answered 400: nobody to list.
                Err(SourceControlError::Status { status: 400, .. }) if query.author.is_some() => {
                    Vec::new()
                }
                Err(e) => return Err(e),
            };
            if rows.len() <= skip {
                return Ok(PullRequestListPage {
                    items,
                    next_cursor: None,
                });
            }
            let count = rows.len();
            for (index, row) in rows.into_iter().enumerate().skip(skip) {
                if items.len() == limit {
                    return Ok(PullRequestListPage {
                        items,
                        next_cursor: Some(format!("{page}:{index}")),
                    });
                }
                if lists(&row, query) {
                    items.push(list_item(row));
                }
            }
            if items.len() == limit {
                return Ok(PullRequestListPage {
                    items,
                    next_cursor: Some(format!("{}:0", page + 1)),
                });
            }
            debug_assert!(count > 0);
            page += 1;
            skip = 0;
        }
        Ok(PullRequestListPage {
            items,
            next_cursor: Some(format!("{page}:0")),
        })
    }

    async fn overview(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestOverview, SourceControlError> {
        let pull = self.pull(repo, number, token).await?;
        Ok(PullRequestOverview {
            number: pull.number,
            state: pull.state_name().to_string(),
            is_draft: pull.is_draft(),
            author_login: pull.user.as_ref().map(|user| user.login.clone()),
            author_avatar_url: pull.user.as_ref().and_then(|user| user.avatar_url.clone()),
            additions: pull.additions.unwrap_or_default(),
            deletions: pull.deletions.unwrap_or_default(),
            changed_files: pull.changed_files.unwrap_or_default(),
            head_ref: pull.head.ref_name.clone(),
            head_sha: pull.head.sha.clone(),
            head_repository: pull.head.repo.as_ref().map(|repo| repo.full_name.clone()),
            base_ref: pull.base.ref_name.clone(),
            base_sha: pull.base.sha.clone(),
            created_at: pull.created_at.as_deref().map(iso),
            updated_at: pull.updated_at.as_deref().map(iso),
            merged_at: pull.merged_at.as_deref().map(iso),
            closed_at: pull.closed_at.as_deref().map(iso),
            // `false` also covers a conflict check still running.
            mergeable: pull.mergeable.filter(|mergeable| *mergeable),
            title: pull.title,
            body: pull.body.unwrap_or_default(),
            url: pull.html_url,
        })
    }

    /// The whole change in one page: Forgejo serves the diff unpaginated.
    async fn patch_page(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        _page: u32,
        token: &str,
    ) -> Result<PullRequestPatchPage, SourceControlError> {
        self.diff(&format!("{}/pulls/{number}.diff", repo_api(repo)), token)
            .await
    }

    async fn commit_patch_page(
        &self,
        repo: &SourceControlRepo,
        sha: &str,
        _page: u32,
        token: &str,
    ) -> Result<PullRequestPatchPage, SourceControlError> {
        self.diff(
            &format!(
                "{}/git/commits/{}.diff",
                repo_api(repo),
                urlencoding::encode(sha)
            ),
            token,
        )
        .await
    }

    async fn activity(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestActivity, SourceControlError> {
        let api = repo_api(repo);
        let comments_url = format!("{api}/issues/{number}/comments");
        let reviews_url = format!("{api}/pulls/{number}/reviews");
        let commits_url = format!("{api}/pulls/{number}/commits?files=false&verification=false");
        let (pull, comments, reviews, commits, viewer) = futures::try_join!(
            self.pull(repo, number, token),
            // Issue comments ignore paging: one read answers every one.
            self.get::<Vec<WireComment>>(&comments_url, token, "comments"),
            self.pages::<WireReview>(&reviews_url, token, "reviews"),
            self.pages::<WireCommit>(&commits_url, token, "commits"),
            self.viewer(token),
        )?;
        // A failed read leaves the pull request without reactions, as
        // `with_reactions` does for a remark, rather than failing the page.
        let pr_reactions = self
            .reactions(&format!("{api}/issues/{number}/reactions"), &viewer, token)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, number, "Forgejo reaction read failed");
                Vec::new()
            });
        let inline_urls: Vec<String> = reviews
            .iter()
            .filter(|review| review.comments_count > 0 && review.state != "PENDING")
            .map(|review| format!("{api}/pulls/{number}/reviews/{}/comments", review.id))
            .collect();
        let inline: Vec<WireComment> = futures::stream::iter(inline_urls)
            .map(|url: String| self.owned_get::<Vec<WireComment>>(url, token))
            .buffered(CONCURRENCY)
            .try_concat()
            .await?;
        let inline_truncated = inline.len() > MAX_REMARKS;
        let comments_truncated = comments.len() > MAX_REMARKS;
        let inline: Vec<WireComment> = inline.into_iter().take(MAX_REMARKS).collect();

        let mut entries: Vec<(PullRequestRemark, Option<u64>)> = comments
            .iter()
            .take(MAX_REMARKS)
            .map(|comment| {
                (
                    remark(comment, PullRequestRemarkKind::IssueComment, &viewer),
                    Some(comment.id),
                )
            })
            .collect();
        entries.extend(
            reviews
                .iter()
                .filter(|review| review.state != "PENDING" && review.state != "REQUEST_REVIEW")
                .map(|review| (review_remark(review), review_comment_id(review))),
        );
        entries.extend(inline.iter().map(|comment| {
            (
                remark(comment, PullRequestRemarkKind::ReviewComment, &viewer),
                Some(comment.id),
            )
        }));
        let mut remarks: Vec<PullRequestRemark> = futures::stream::iter(entries)
            .map(|(remark, reaction_id): (PullRequestRemark, Option<u64>)| {
                self.with_reactions(remark, reaction_id, &api, &viewer, token)
            })
            .buffered(CONCURRENCY)
            .try_collect()
            .await?;
        remarks.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        let review_threads = inline
            .iter()
            .map(|comment| {
                let reactions = remarks
                    .iter()
                    .find(|remark| remark.id == comment.id.to_string())
                    .map_or_default(|remark| remark.reactions.clone());
                review_thread(comment, reactions, &viewer)
            })
            .collect();
        let mut reviewers: Vec<PullRequestActor> = Vec::new();
        for user in pull
            .requested_reviewers
            .iter()
            .chain(reviews.iter().filter_map(|review| review.user.as_ref()))
        {
            if !reviewers.iter().any(|known| known.login == user.login) {
                reviewers.push(actor(user));
            }
        }
        Ok(PullRequestActivity {
            author: pull.user.as_ref().map(actor),
            reviewers,
            remark_count: remarks.len() as u64,
            remarks_truncated: comments_truncated || inline_truncated,
            remarks,
            review_threads,
            review_threads_truncated: inline_truncated,
            commits: commits.iter().map(commit_entry).collect(),
            reactions: pr_reactions,
        })
    }

    /// A Forgejo thread is one comment, all of which the activity read
    /// already handed out.
    async fn thread_comments(
        &self,
        _repo: &SourceControlRepo,
        _number: u64,
        _thread_id: &str,
        _cursor: Option<&str>,
        _token: &str,
    ) -> Result<ReviewThreadCommentPage, SourceControlError> {
        Ok(ReviewThreadCommentPage::default())
    }

    async fn status(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<PullRequestStatus, SourceControlError> {
        let (pull, repository, viewer) = futures::try_join!(
            self.pull(repo, number, token),
            self.repository(repo, token),
            self.viewer(token),
        )?;
        let open = pull.state_name() == "open";
        let (checks, auto_merge) = futures::join!(self.checks(repo, &pull, token), async {
            if open {
                self.auto_merge_scheduled(repo, number, token).await
            } else {
                None
            }
        });
        let author = pull.user.as_ref().map(|user| user.login.as_str());
        let can_write =
            repository.permissions.as_ref().is_some_and(|p| p.push) && !repository.archived;
        let did_author = !viewer.is_empty() && author == Some(viewer.as_str());
        let rights = PullRequestViewerRights {
            can_write,
            can_triage: can_write,
            can_delete_branch: false,
            can_update: !repository.archived && (can_write || did_author),
            did_author,
            can_update_branch: can_write && open,
            // Forgejo's merge endpoint schedules only when asked to.
            can_merge_now: false,
            merge_commit_allowed: repository.allow_merge_commits.unwrap_or(true),
            squash_merge_allowed: repository.allow_squash_merge.unwrap_or(true),
            rebase_merge_allowed: repository.allow_rebase.unwrap_or(true),
            auto_merge_allowed: true,
            rebase_update_allowed: repository.allow_rebase_update.unwrap_or(false),
            // The scheduling timeline event carries no method; T3 reads only
            // whether one is set.
            auto_merge_method: auto_merge
                .filter(|scheduled| *scheduled)
                .map(|_| "merge".to_string()),
        };
        Ok(PullRequestStatus {
            labels: pull
                .labels
                .iter()
                .map(|label| PullRequestLabel {
                    name: label.name.clone(),
                    color: label.color.clone(),
                })
                .collect(),
            requested_reviewers: pull.requested_reviewers.iter().map(actor).collect(),
            checks: checks?,
            viewer: Some(rights),
            merge_queue: None,
            merge_queue_removal: None,
        })
    }

    async fn write(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        write: &PullRequestWrite,
        token: &str,
    ) -> Result<(), SourceControlError> {
        let api = repo_api(repo);
        let pull_url = format!("{api}/pulls/{number}");
        let what = format!("pull request #{number}");
        match write {
            PullRequestWrite::Comment { body } => {
                self.send(
                    Method::POST,
                    &format!("{api}/issues/{number}/comments"),
                    Some(json!({ "body": body })),
                    token,
                    &what,
                )
                .await
            }
            PullRequestWrite::ReplyToThread { .. } => Err(unsupported("thread replies")),
            PullRequestWrite::SetThreadResolution { .. } => Err(unsupported("thread resolution")),
            PullRequestWrite::SubmitReview {
                verdict,
                body,
                comments,
                expected_head,
            } => {
                let pull = self.pull(repo, number, token).await?;
                still_at(&pull, expected_head.as_deref())?;
                let comments: Vec<_> = comments
                    .iter()
                    .map(|comment| {
                        let old = comment.position.side == DiffSide::Left;
                        json!({
                            "path": comment.path,
                            "body": comment.body,
                            "old_position": if old { comment.position.line } else { 0 },
                            "new_position": if old { 0 } else { comment.position.line },
                        })
                    })
                    .collect();
                self.send(
                    Method::POST,
                    &format!("{pull_url}/reviews"),
                    Some(json!({
                        "event": match verdict {
                            ReviewVerdict::Approve => "APPROVED",
                            ReviewVerdict::RequestChanges => "REQUEST_CHANGES",
                            ReviewVerdict::Comment => "COMMENT",
                        },
                        "body": body,
                        "commit_id": pull.head.sha,
                        "comments": comments,
                    })),
                    token,
                    &what,
                )
                .await
            }
            PullRequestWrite::SetReaction {
                subject_id,
                content,
                reacted,
            } => {
                let content = REACTIONS
                    .iter()
                    .find(|(t3, _)| t3 == content)
                    .map(|(_, forgejo)| *forgejo)
                    .ok_or_else(|| SourceControlError::Rejected {
                        label: "Forgejo",
                        message: format!("`{content}` is not a reaction Forgejo has."),
                    })?;
                let url = match subject_id {
                    Some(subject) => format!(
                        "{api}/issues/comments/{}/reactions",
                        self.reaction_subject(repo, number, subject, token).await?
                    ),
                    None => format!("{api}/issues/{number}/reactions"),
                };
                let method = if *reacted {
                    Method::POST
                } else {
                    Method::DELETE
                };
                self.send(
                    method,
                    &url,
                    Some(json!({ "content": content })),
                    token,
                    &what,
                )
                .await
            }
            PullRequestWrite::Update { title, body, .. } => {
                let mut edit = serde_json::Map::new();
                if let Some(title) = title {
                    edit.insert("title".into(), json!(title));
                }
                if let Some(body) = body {
                    edit.insert("body".into(), json!(body));
                }
                self.send(Method::PATCH, &pull_url, Some(edit.into()), token, &what)
                    .await
            }
            PullRequestWrite::UpdateComment {
                comment_id, body, ..
            } => {
                let id: u64 = comment_id
                    .parse()
                    .map_err(|_| unsupported("editing a review's summary"))?;
                self.send(
                    Method::PATCH,
                    &format!("{api}/issues/comments/{id}"),
                    Some(json!({ "body": body })),
                    token,
                    &format!("comment {id}"),
                )
                .await
            }
            PullRequestWrite::SetLabels { labels, applied } => {
                self.set_labels(repo, number, labels, *applied, token).await
            }
            PullRequestWrite::RequestReviewers {
                users,
                teams,
                requested,
            } => {
                let method = if *requested {
                    Method::POST
                } else {
                    Method::DELETE
                };
                self.send(
                    method,
                    &format!("{pull_url}/requested_reviewers"),
                    Some(json!({ "reviewers": users, "team_reviewers": teams })),
                    token,
                    &what,
                )
                .await
            }
            PullRequestWrite::Action(action) => match action {
                PullRequestAction::Merge {
                    method,
                    expected_head,
                } => {
                    self.merge(
                        repo,
                        number,
                        *method,
                        expected_head.as_deref(),
                        false,
                        token,
                    )
                    .await
                }
                PullRequestAction::EnableAutoMerge {
                    method,
                    expected_head,
                } => {
                    self.merge(repo, number, *method, expected_head.as_deref(), true, token)
                        .await
                }
                PullRequestAction::DisableAutoMerge => {
                    self.send(
                        Method::DELETE,
                        &format!("{pull_url}/merge"),
                        None,
                        token,
                        &what,
                    )
                    .await
                }
                PullRequestAction::Close | PullRequestAction::Reopen => {
                    let state = if *action == PullRequestAction::Close {
                        "closed"
                    } else {
                        "open"
                    };
                    self.send(
                        Method::PATCH,
                        &pull_url,
                        Some(json!({ "state": state })),
                        token,
                        &what,
                    )
                    .await
                }
                PullRequestAction::UpdateBranch { rebase } => {
                    let style = if *rebase { "rebase" } else { "merge" };
                    self.send(
                        Method::POST,
                        &format!("{pull_url}/update?style={style}"),
                        None,
                        token,
                        &what,
                    )
                    .await
                }
                PullRequestAction::Ready | PullRequestAction::Draft => {
                    Err(unsupported("draft pull requests"))
                }
                PullRequestAction::DeleteBranch => Err(unsupported("deleting a branch")),
            },
        }
    }

    async fn label_candidates(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Candidates<PullRequestLabelCandidate>, SourceControlError> {
        let (pull, (labels, _)) =
            futures::try_join!(self.pull(repo, number, token), self.labels(repo, token))?;
        Ok(Candidates {
            candidates: labels
                .into_iter()
                .map(|label| PullRequestLabelCandidate {
                    is_applied: pull.labels.iter().any(|applied| applied.id == label.id),
                    name: label.name,
                    color: label.color,
                    description: label.description.filter(|d| !d.is_empty()),
                })
                .collect(),
            truncated: false,
        })
    }

    /// The repository's assignees, unpaginated in Forgejo; `query` is not
    /// searched, as the definition's `reviewer_search` says.
    async fn reviewer_candidates(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        _query: Option<&str>,
        token: &str,
    ) -> Result<Candidates<PullRequestReviewerCandidate>, SourceControlError> {
        let assignees_url = format!("{}/assignees", repo_api(repo));
        let (pull, users) = futures::try_join!(
            self.pull(repo, number, token),
            self.get::<Vec<WireUser>>(&assignees_url, token, "assignees"),
        )?;
        let author = pull.user.as_ref().map(|user| user.login.as_str());
        Ok(Candidates {
            candidates: users
                .iter()
                .filter(|user| Some(user.login.as_str()) != author)
                .map(|user| PullRequestReviewerCandidate {
                    actor: actor(user),
                    is_requested: pull
                        .requested_reviewers
                        .iter()
                        .any(|reviewer| reviewer.login == user.login),
                })
                .collect(),
            truncated: false,
        })
    }

    async fn file_stats(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: &str,
    ) -> Result<Option<Vec<PullRequestFileStat>>, SourceControlError> {
        let files: Vec<WireChangedFile> = self
            .pages(
                &format!("{}/pulls/{number}/files", repo_api(repo)),
                token,
                "changed files",
            )
            .await?;
        Ok(Some(
            files
                .into_iter()
                .map(|file| PullRequestFileStat {
                    path: file.filename,
                    additions: file.additions,
                    deletions: file.deletions,
                })
                .collect(),
        ))
    }

    async fn file_contents(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        file: &ChangedFile<'_>,
        token: &str,
    ) -> Result<FileContentsPair, SourceControlError> {
        let pull = self.pull(repo, number, token).await?;
        let (old_ref, new_ref) = match file.commit {
            Some(sha) => {
                let commit: WireCommit = self
                    .get(
                        &format!(
                            "{}/git/commits/{}?files=false&verification=false",
                            repo_api(repo),
                            urlencoding::encode(sha)
                        ),
                        token,
                        &format!("commit {sha}"),
                    )
                    .await?;
                (
                    commit.parents.first().map(|parent| parent.sha.clone()),
                    sha.to_string(),
                )
            }
            None => (
                Some(
                    pull.merge_base
                        .clone()
                        .filter(|base| !base.is_empty())
                        .unwrap_or_else(|| pull.base.sha.clone()),
                ),
                pull.head.sha.clone(),
            ),
        };
        let full_name = repo.to_string();
        let head_name = pull
            .head
            .repo
            .as_ref()
            .map_or_else(|| full_name.clone(), |head| head.full_name.clone());
        let old = async {
            match old_ref {
                Some(old_ref) if file.change != FileChangeType::New => {
                    self.raw(repo, &full_name, &old_ref, file.old_path, token)
                        .await
                }
                _ => Ok(String::new()),
            }
        };
        let new = async {
            if file.change == FileChangeType::Deleted {
                Ok(String::new())
            } else {
                self.raw(repo, &head_name, &new_ref, file.new_path, token)
                    .await
            }
        };
        let (old_contents, new_contents) = futures::try_join!(old, new)?;
        Ok(FileContentsPair {
            old_contents,
            new_contents,
        })
    }

    async fn artifacts(
        &self,
        _repo: &SourceControlRepo,
        _number: u64,
        _page: u32,
        _head_sha: Option<&str>,
        _token: &str,
    ) -> Result<PullRequestArtifactPage, SourceControlError> {
        Err(unsupported("pull request artifacts"))
    }
}
