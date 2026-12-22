use std::time::Duration;

use async_trait::async_trait;
use moatless_core::git_provider::GitProviderError;
use moatless_ports::source_control::{
    BranchList, DirectoryEntry, DirectoryEntryKind, OrganizationListing, OrganizationRepository,
    SourceControl, SourceControlError,
};
use moatless_source_control::rest::{Redirects, Rest, http_client};
use moatless_types::http::HttpTimeouts;
use moatless_types::source_control::SourceControlRepo;
use serde::Deserialize;
use tracing::warn;

const JSON: &str = "application/vnd.github+json";

/// The most pages a listing reads: 2000 branches or repositories.
const MAX_PAGES: usize = 20;
const PAGE_SIZE: usize = 100;

/// GitHub's REST repository reads.
pub struct GithubSourceControl {
    rest: Rest,
    timeouts: HttpTimeouts,
    archive_timeout: Duration,
    api_base: String,
}

#[derive(Deserialize)]
struct ContentEntry {
    name: String,
    #[serde(rename = "type")]
    entry_type: String,
}

#[derive(Deserialize)]
struct SymlinkObject {
    #[serde(default)]
    target: Option<String>,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct RepoMetadata {
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct Owner {
    login: String,
}

#[derive(Deserialize)]
struct ListedRepo {
    name: String,
    html_url: String,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    disabled: bool,
    owner: Option<Owner>,
    default_branch: Option<String>,
    description: Option<String>,
}

impl From<ListedRepo> for OrganizationRepository {
    fn from(repo: ListedRepo) -> Self {
        Self {
            name: repo.name,
            html_url: repo.html_url,
            archived: repo.archived || repo.disabled,
            owner_login: repo.owner.map(|owner| owner.login),
            default_branch: repo.default_branch,
            description: repo.description,
        }
    }
}

impl GithubSourceControl {
    /// Reads through `api_base`, which has no trailing slash. An archive read
    /// is bounded by `archive_timeout` rather than `timeouts.total`.
    pub fn new(
        timeouts: HttpTimeouts,
        archive_timeout: Duration,
        api_base: &str,
    ) -> Result<Self, reqwest::Error> {
        let client = http_client(timeouts, moatless_core::USER_AGENT, None, Redirects::Follow)?;
        Ok(Self {
            rest: Rest::new(client, "GitHub", "Bearer"),
            timeouts,
            archive_timeout,
            api_base: api_base.to_string(),
        })
    }

    fn root(&self, repo: &SourceControlRepo) -> String {
        format!("{}/repos/{}/{}", self.api_base, repo.owner(), repo.name())
    }

    fn contents_url(&self, repo: &SourceControlRepo, path: &str, git_ref: Option<&str>) -> String {
        let url = format!("{}/contents/{path}", self.root(repo));
        match git_ref {
            Some(git_ref) => format!("{url}?ref={}", urlencoding::encode(git_ref)),
            None => url,
        }
    }

    async fn list_pages(
        &self,
        path: &str,
        token: &str,
    ) -> Result<Option<Vec<ListedRepo>>, SourceControlError> {
        self.rest
            .get_pages(
                &format!("{}/{path}&per_page={PAGE_SIZE}", self.api_base),
                JSON,
                Some(token),
                usize::MAX,
            )
            .await
    }
}

#[async_trait]
impl SourceControl for GithubSourceControl {
    async fn repository_readable(
        &self,
        repo: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<bool, SourceControlError> {
        let found: Option<serde_json::Value> =
            self.rest.get_json(&self.root(repo), JSON, token).await?;
        Ok(found.is_some())
    }

    async fn list_directory(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        git_ref: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SourceControlError> {
        let entries: Option<Vec<ContentEntry>> = self
            .rest
            .get_json(&self.contents_url(repo, path, git_ref), JSON, token)
            .await?;
        Ok(entries.map(|entries| entries.into_iter().map(directory_entry).collect()))
    }

    async fn symlink_target(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        // GitHub serves a symlink's own object only under this media type: ask
        // for the default one and it answers with the target file's content.
        let link: Option<SymlinkObject> = self
            .rest
            .get_json(
                &self.contents_url(repo, path, None),
                "application/vnd.github.object+json",
                token,
            )
            .await?;
        Ok(link.and_then(|link| link.target))
    }

    async fn read_file(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        git_ref: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        self.rest
            .get_text(
                &self.contents_url(repo, path, git_ref),
                "application/vnd.github.raw+json",
                token,
            )
            .await
    }

    async fn branch_head(
        &self,
        repo: &SourceControlRepo,
        branch: Option<&str>,
        token: Option<&str>,
    ) -> Result<String, SourceControlError> {
        let reference = urlencoding::encode(branch.unwrap_or("HEAD"));
        let sha = self
            .rest
            .get_text(
                &format!("{}/commits/{reference}", self.root(repo)),
                "application/vnd.github.sha",
                token,
            )
            .await?
            .ok_or(SourceControlError::Status {
                label: "GitHub",
                status: 404,
                body: String::new(),
            })?;
        Ok(sha.trim().to_string())
    }

    async fn archive(
        &self,
        repo: &SourceControlRepo,
        version: &str,
        token: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, SourceControlError> {
        // Redirects to codeload, which reqwest follows without the
        // `Authorization` header; the redirect URL carries its own token.
        self.rest
            .get_bytes(
                &format!("{}/tarball/{version}", self.root(repo)),
                JSON,
                token,
                Some(self.archive_timeout),
                ("archive", max_bytes),
            )
            .await
    }

    async fn default_branch(
        &self,
        repo: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        let metadata: Option<RepoMetadata> =
            self.rest.get_json(&self.root(repo), JSON, token).await?;
        Ok(metadata.and_then(|metadata| metadata.default_branch))
    }

    async fn list_branches(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<BranchList, SourceControlError> {
        let branches: Vec<Named> = self
            .rest
            .get_pages(
                &format!("{}/branches?per_page={PAGE_SIZE}", self.root(repo)),
                JSON,
                Some(token),
                MAX_PAGES,
            )
            .await?
            .ok_or_else(|| SourceControlError::RepositoryForbidden {
                host: moatless_types::source_control::GITHUB_HOST.to_string(),
                owner: repo.owner().to_string(),
                repo: repo.name().to_string(),
            })?;
        // Best effort: the listing is the answer, the default only orders it.
        let default_branch = match self
            .rest
            .get_json::<RepoMetadata>(&self.root(repo), JSON, Some(token))
            .await
        {
            Ok(metadata) => metadata.and_then(|metadata| metadata.default_branch),
            Err(e) => {
                warn!(repository = %repo, error = %e, "GitHub repo metadata unreadable");
                None
            }
        };
        Ok(BranchList {
            branches: branches.into_iter().map(|branch| branch.name).collect(),
            default_branch,
        })
    }

    async fn check_access(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<(), SourceControlError> {
        moatless_core::github_client::check_github_repo_access(
            self.timeouts,
            &self.api_base,
            token,
            repo.owner(),
            repo.name(),
        )
        .await
        .map_err(access_error)
    }

    /// Reads `/orgs/{owner}/repos`, and for a user account `/user/repos` when
    /// the token is that user's, else the public `/users/{owner}/repos`.
    async fn list_owner_repositories(
        &self,
        owner: &str,
        token: &str,
    ) -> Result<OrganizationListing, SourceControlError> {
        let complete = |repositories: Vec<ListedRepo>| OrganizationListing {
            repositories: repositories.into_iter().map(Into::into).collect(),
            complete: true,
        };
        if let Some(repos) = self
            .list_pages(&format!("orgs/{owner}/repos?type=all"), token)
            .await?
        {
            return Ok(complete(repos));
        }
        // reason: an unreadable `/user` only means the token is not `owner`'s.
        let login = self
            .rest
            .get_json::<Owner>(&format!("{}/user", self.api_base), JSON, Some(token))
            .await
            .ok()
            .flatten()
            .map(|user| user.login);
        if login.is_some_and(|login| login.eq_ignore_ascii_case(owner)) {
            let repos = self
                .list_pages("user/repos?affiliation=owner&visibility=all", token)
                .await?
                .unwrap_or_default()
                .into_iter()
                .filter(|r| {
                    r.owner
                        .as_ref()
                        .is_some_and(|o| o.login.eq_ignore_ascii_case(owner))
                })
                .collect();
            return Ok(complete(repos));
        }
        let repos = self
            .list_pages(&format!("users/{owner}/repos?type=owner"), token)
            .await?
            .ok_or(SourceControlError::Status {
                label: "GitHub",
                status: 404,
                body: format!("no GitHub account {owner}"),
            })?;
        Ok(OrganizationListing {
            repositories: repos.into_iter().map(Into::into).collect(),
            complete: false,
        })
    }

    async fn owner_repository(
        &self,
        owner: &str,
        name: &str,
        token: &str,
    ) -> Result<Option<OrganizationRepository>, SourceControlError> {
        let repo: Option<ListedRepo> = self
            .rest
            .get_json(
                &format!("{}/repos/{owner}/{name}", self.api_base),
                JSON,
                Some(token),
            )
            .await?;
        Ok(repo.map(Into::into))
    }
}

fn directory_entry(entry: ContentEntry) -> DirectoryEntry {
    DirectoryEntry {
        name: entry.name,
        kind: match entry.entry_type.as_str() {
            "file" => DirectoryEntryKind::File,
            "dir" => DirectoryEntryKind::Directory,
            "symlink" => DirectoryEntryKind::Symlink,
            _ => DirectoryEntryKind::Other,
        },
    }
}

/// [`GitProviderError`] in the facet's vocabulary, keeping its message.
pub(crate) fn access_error(e: GitProviderError) -> SourceControlError {
    match e {
        GitProviderError::RateLimited { retry_at, .. } => SourceControlError::RateLimited {
            label: "GitHub",
            retry_at,
        },
        GitProviderError::RepositoryForbidden { host, owner, repo } => {
            SourceControlError::RepositoryForbidden { host, owner, repo }
        }
        GitProviderError::Rejected { status, body, .. } => SourceControlError::Status {
            label: "GitHub",
            status: status.as_u16(),
            body,
        },
        other => SourceControlError::Transport {
            label: "GitHub",
            source: Box::new(other),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serves `router` on a loopback port and returns its `http` origin.
    async fn serve(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn an_archive_follows_its_redirect_to_another_origin() {
        let codeload = serve(axum::Router::new().route(
            "/o/r/legacy.tar.gz/main",
            axum::routing::get(|| async { "tarball" }),
        ))
        .await;
        let location = format!("{codeload}/o/r/legacy.tar.gz/main");
        let api = serve(axum::Router::new().route(
            "/repos/o/r/tarball/main",
            axum::routing::get(move || {
                let location = location.clone();
                async move { (axum::http::StatusCode::FOUND, [("location", location)]) }
            }),
        ))
        .await;
        let timeouts = HttpTimeouts {
            connect: Duration::from_secs(5),
            total: Duration::from_secs(5),
        };
        let Ok(github) = GithubSourceControl::new(timeouts, Duration::from_secs(5), &api) else {
            panic!("the client builds");
        };
        let repo = SourceControlRepo::github("o", "r");

        let archive = github.archive(&repo, "main", Some("t"), 1024).await;

        match archive {
            Ok(Some(bytes)) => assert_eq!(bytes, b"tarball"),
            other => panic!("expected the redirected archive, got {other:?}"),
        }
    }

    /// The sandbox preflight starts a task on both answers and refuses it on
    /// [`SourceControlError::RepositoryForbidden`].
    #[tokio::test]
    async fn an_access_check_keeps_an_outage_apart_from_a_refusal() {
        let api = serve(axum::Router::new().route(
            "/repos/o/r",
            axum::routing::get(|| async {
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "No server is currently available to service your request.",
                )
            }),
        ))
        .await;
        // Bound and dropped, so nothing listens on it.
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let timeouts = HttpTimeouts {
            connect: Duration::from_secs(5),
            total: Duration::from_secs(5),
        };
        let check = async |origin: &str| {
            let Ok(github) = GithubSourceControl::new(timeouts, Duration::from_secs(5), origin)
            else {
                panic!("the client builds");
            };
            github
                .check_access(&SourceControlRepo::github("o", "r"), "t")
                .await
        };

        let unavailable = check(&api).await;
        assert!(
            matches!(
                unavailable,
                Err(SourceControlError::Status { status: 503, .. })
            ),
            "{unavailable:?}"
        );
        let unreachable = check(&closed).await;
        assert!(
            matches!(unreachable, Err(SourceControlError::Transport { .. })),
            "{unreachable:?}"
        );
    }

    #[test]
    fn symlink_object_deserialises_target() {
        let json = r#"{
            "name": "code-review",
            "path": ".claude/skills/code-review",
            "type": "symlink",
            "target": "../../.agents/skills/code-review"
        }"#;
        let link: SymlinkObject = serde_json::from_str(json).unwrap();
        assert_eq!(
            link.target.as_deref(),
            Some("../../.agents/skills/code-review")
        );

        // Directory objects carry `"target": null` — must not fail to parse.
        let dir = r#"{"name": "skills", "type": "dir", "target": null}"#;
        let link: SymlinkObject = serde_json::from_str(dir).unwrap();
        assert!(link.target.is_none());
    }
}
