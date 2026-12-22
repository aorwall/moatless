//! The GitLab definition, its factory and its facets.

use std::sync::Arc;

use crate::policy::GitlabPolicy;
use async_trait::async_trait;
use moatless_ports::identity::{GitHostTokenError, GitHostTokenIssuer};
use moatless_ports::source_control::{
    BranchList, DirectoryEntry, DriverFactory, OrganizationListing, OrganizationRepository,
    ProviderCredentials, SourceControl, SourceControlDriver, SourceControlError,
};
use moatless_source_control::rest::{Redirects, Rest, http_client};
use moatless_types::access_control::Actor;
use moatless_types::http::HttpTimeouts;
use moatless_types::source_control::{
    Capabilities, Definition, GITLAB_HOST, RemoteShape, SourceControlAccount,
    SourceControlProviderKind, SourceControlRepo, Terminology,
};
use serde::Deserialize;

/// The most pages a branch listing reads: 2000 branches.
const MAX_PAGES: usize = 20;

/// GitLab's baseline. Its merge requests are not served, so no pull-request
/// capability is claimed.
pub fn definition() -> Definition {
    Definition {
        kind: SourceControlProviderKind::Gitlab,
        label: "GitLab",
        pull_request_segment: "-/merge_requests",
        terminology: Terminology {
            short_label: "MR",
            singular: "merge request",
            plural: "merge requests",
        },
        capabilities: Capabilities {
            reply_in_thread: false,
            resolve_thread: false,
            draft: false,
            stacks: false,
            search: false,
            check_runs: false,
            auto_merge: false,
            review_summary_required_on_request_changes: false,
            actions_api: false,
            delete_branch: false,
            range_comments: false,
            reviewer_search: false,
            artifacts: false,
        },
        remote: RemoteShape::AnyHost,
    }
}

/// Builds the `gitlab.com` instance.
pub struct GitlabDriverFactory {
    definition: Definition,
    timeouts: HttpTimeouts,
    tokens: Arc<dyn GitHostTokenIssuer>,
}

impl GitlabDriverFactory {
    pub fn new(timeouts: HttpTimeouts, tokens: Arc<dyn GitHostTokenIssuer>) -> Self {
        Self {
            definition: definition(),
            timeouts,
            tokens,
        }
    }
}

#[async_trait]
impl DriverFactory for GitlabDriverFactory {
    fn definition(&self) -> &Definition {
        &self.definition
    }

    async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError> {
        if host != GITLAB_HOST {
            return Err(unsupported("a host other than gitlab.com"));
        }
        let client = http_client(
            self.timeouts,
            moatless_core::USER_AGENT,
            None,
            Redirects::Follow,
        )
        .map_err(|source| SourceControlError::Transport {
            label: "GitLab",
            source: Box::new(source),
        })?;
        Ok(SourceControlDriver {
            definition: self.definition.clone(),
            host: host.to_string(),
            source_control: Arc::new(GitlabSourceControl {
                rest: Rest::new(client, "GitLab", "Bearer"),
            }),
            pull_requests: None,
            pull_request_reviews: None,
            events: None,
            credentials: Arc::new(GitlabCredentials {
                tokens: self.tokens.clone(),
            }),
            policy: Arc::new(GitlabPolicy),
        })
    }
}

fn unsupported(operation: &'static str) -> SourceControlError {
    SourceControlError::Unsupported {
        provider: SourceControlProviderKind::Gitlab,
        operation,
    }
}

/// GitLab's REST v4 repository reads.
struct GitlabSourceControl {
    rest: Rest,
}

impl GitlabSourceControl {
    fn project(repo: &SourceControlRepo) -> String {
        format!(
            "https://{GITLAB_HOST}/api/v4/projects/{}",
            urlencoding::encode(&repo.to_string())
        )
    }
}

#[async_trait]
impl SourceControl for GitlabSourceControl {
    async fn repository_readable(
        &self,
        _repo: &SourceControlRepo,
        _token: Option<&str>,
    ) -> Result<bool, SourceControlError> {
        Err(unsupported("reading repository contents"))
    }

    async fn list_directory(
        &self,
        _repo: &SourceControlRepo,
        _path: &str,
        _git_ref: Option<&str>,
        _token: Option<&str>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SourceControlError> {
        Err(unsupported("listing a directory"))
    }

    async fn symlink_target(
        &self,
        _repo: &SourceControlRepo,
        _path: &str,
        _token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        Err(unsupported("reading a symlink"))
    }

    /// Needs a token: GitLab's raw file endpoint is read only as a member.
    async fn read_file(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        git_ref: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        let token = token.ok_or(SourceControlError::Unauthorized {
            label: "GitLab",
            status: 401,
        })?;
        let url = format!(
            "{}/repository/files/{}/raw?ref={}",
            Self::project(repo),
            urlencoding::encode(path),
            git_ref.unwrap_or("HEAD")
        );
        self.rest.get_text(&url, "*/*", Some(token)).await
    }

    async fn branch_head(
        &self,
        _repo: &SourceControlRepo,
        _branch: Option<&str>,
        _token: Option<&str>,
    ) -> Result<String, SourceControlError> {
        Err(unsupported("reading a branch head"))
    }

    async fn archive(
        &self,
        _repo: &SourceControlRepo,
        _version: &str,
        _token: Option<&str>,
        _max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, SourceControlError> {
        Err(unsupported("reading an archive"))
    }

    async fn default_branch(
        &self,
        repo: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        #[derive(Deserialize)]
        struct Project {
            default_branch: Option<String>,
        }
        let project: Option<Project> = self
            .rest
            .get_json(&Self::project(repo), "application/json", token)
            .await?;
        Ok(project.and_then(|project| project.default_branch))
    }

    async fn list_branches(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<BranchList, SourceControlError> {
        #[derive(Deserialize)]
        struct Branch {
            name: String,
            default: Option<bool>,
        }
        let branches: Vec<Branch> = self
            .rest
            .get_pages(
                &format!("{}/repository/branches?per_page=100", Self::project(repo)),
                "application/json",
                Some(token),
                MAX_PAGES,
            )
            .await?
            .ok_or_else(|| SourceControlError::RepositoryForbidden {
                host: GITLAB_HOST.to_string(),
                owner: repo.owner().to_string(),
                repo: repo.name().to_string(),
            })?;
        let default_branch = branches
            .iter()
            .find(|b| b.default == Some(true))
            .map(|b| b.name.clone());
        Ok(BranchList {
            branches: branches.into_iter().map(|b| b.name).collect(),
            default_branch,
        })
    }

    /// No probe is defined: resolving the credential is the whole check.
    async fn check_access(
        &self,
        _repo: &SourceControlRepo,
        _token: &str,
    ) -> Result<(), SourceControlError> {
        Ok(())
    }

    async fn list_owner_repositories(
        &self,
        _owner: &str,
        _token: &str,
    ) -> Result<OrganizationListing, SourceControlError> {
        Err(unsupported("listing an organization's repositories"))
    }

    async fn owner_repository(
        &self,
        _owner: &str,
        _name: &str,
        _token: &str,
    ) -> Result<Option<OrganizationRepository>, SourceControlError> {
        Err(unsupported("listing an organization's repositories"))
    }
}

/// GitLab has one stored credential, whatever the repository.
struct GitlabCredentials {
    tokens: Arc<dyn GitHostTokenIssuer>,
}

#[async_trait]
impl ProviderCredentials for GitlabCredentials {
    fn account(&self, _repo: &SourceControlRepo) -> SourceControlAccount {
        SourceControlAccount::Gitlab
    }

    async fn token(
        &self,
        actor: &Actor,
        repo: &SourceControlRepo,
    ) -> Result<String, GitHostTokenError> {
        self.tokens.token(actor, &self.account(repo)).await
    }

    fn profile_link(&self, login: &str) -> String {
        format!("[@{login}](https://{GITLAB_HOST}/{login})")
    }
}
