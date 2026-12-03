//! The GitHub definition, its factory and its credentials facet.

use crate::events::GithubEvents;
use crate::pull_requests::GithubPullRequests;
use crate::source_control::GithubSourceControl;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use moatless_ports::identity::{GitHostTokenError, GitHostTokenIssuer};
use moatless_ports::source_control::{
    DriverFactory, ProviderCredentials, PullRequestReviews, SourceControlDriver, SourceControlError,
};
use moatless_types::access_control::Actor;
use moatless_types::http::HttpTimeouts;
use moatless_types::source_control::{
    Capabilities, Definition, GITHUB_HOST, RemoteShape, SourceControlAccount,
    SourceControlProviderKind, SourceControlRepo, Terminology,
};

/// GitHub's baseline, from T3 Code's GitHub definition.
pub fn definition() -> Definition {
    Definition {
        kind: SourceControlProviderKind::Github,
        label: "GitHub",
        pull_request_segment: "pull",
        terminology: Terminology {
            short_label: "PR",
            singular: "pull request",
            plural: "pull requests",
        },
        capabilities: Capabilities {
            reply_in_thread: true,
            resolve_thread: true,
            draft: true,
            stacks: true,
            search: true,
            check_runs: true,
            auto_merge: true,
            review_summary_required_on_request_changes: false,
            actions_api: true,
            delete_branch: true,
            range_comments: true,
            reviewer_search: true,
        },
        remote: RemoteShape::FixedHost(GITHUB_HOST),
    }
}

/// Builds the GitHub instance.
pub struct GithubDriverFactory {
    definition: Definition,
    api_base: String,
    timeouts: HttpTimeouts,
    archive_timeout: Duration,
    tokens: Arc<dyn GitHostTokenIssuer>,
    reviews: Option<Arc<dyn PullRequestReviews>>,
}

impl GithubDriverFactory {
    /// `api_base` is `Config::github_api_base`, which an E2E run points at its
    /// mock. An archive read is bounded by `archive_timeout`.
    pub fn new(
        api_base: impl Into<String>,
        timeouts: HttpTimeouts,
        archive_timeout: Duration,
        tokens: Arc<dyn GitHostTokenIssuer>,
    ) -> Self {
        Self {
            definition: definition(),
            api_base: api_base.into().trim_end_matches('/').to_string(),
            timeouts,
            archive_timeout,
            tokens,
            reviews: None,
        }
    }

    /// Serve T3's pull request page through `reviews`, which lives beside the
    /// GraphQL client the GitHub adapter already holds.
    #[must_use]
    pub fn with_reviews(mut self, reviews: Arc<dyn PullRequestReviews>) -> Self {
        self.reviews = Some(reviews);
        self
    }
}

#[async_trait]
impl DriverFactory for GithubDriverFactory {
    fn definition(&self) -> &Definition {
        &self.definition
    }

    async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError> {
        if host != GITHUB_HOST {
            return Err(SourceControlError::Unsupported {
                provider: SourceControlProviderKind::Github,
                operation: "a host other than github.com",
            });
        }
        let source_control =
            GithubSourceControl::new(self.timeouts, self.archive_timeout, &self.api_base).map_err(
                |source| SourceControlError::Transport {
                    label: "GitHub",
                    source: Box::new(source),
                },
            )?;
        let pull_requests = || {
            GithubPullRequests::new(self.timeouts, &self.api_base).map_err(|source| {
                SourceControlError::Transport {
                    label: "GitHub",
                    source: Box::new(source),
                }
            })
        };
        Ok(SourceControlDriver {
            definition: self.definition.clone(),
            host: host.to_string(),
            source_control: Arc::new(source_control),
            pull_requests: Some(Arc::new(pull_requests()?)),
            pull_request_reviews: self.reviews.clone(),
            events: Some(Arc::new(GithubEvents::new(pull_requests()?))),
            credentials: Arc::new(GithubCredentials {
                tokens: self.tokens.clone(),
            }),
        })
    }
}

/// A repository's credential is its owner's: an App installation is per
/// account, and a capped identity is checked per repository.
struct GithubCredentials {
    tokens: Arc<dyn GitHostTokenIssuer>,
}

#[async_trait]
impl ProviderCredentials for GithubCredentials {
    fn account(&self, repo: &SourceControlRepo) -> SourceControlAccount {
        SourceControlAccount::Github {
            owner: repo.owner().to_string(),
            // An empty name stands for the owner itself, as a hook's or a
            // listing's target is.
            repository: (!repo.name().is_empty()).then(|| repo.name().to_string()),
        }
    }

    async fn token(
        &self,
        actor: &Actor,
        repo: &SourceControlRepo,
    ) -> Result<String, GitHostTokenError> {
        self.tokens.token(actor, &self.account(repo)).await
    }
}
