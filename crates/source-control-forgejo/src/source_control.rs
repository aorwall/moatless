use std::time::Duration;

use async_trait::async_trait;
use moatless_ports::source_control::{
    BranchList, DirectoryEntry, DirectoryEntryKind, OrganizationListing, OrganizationRepository,
    SourceControl, SourceControlError,
};
use moatless_types::source_control::SourceControlRepo;
use serde::Deserialize;
use tracing::warn;

use crate::client::{ForgejoClient, base_url, repo_api};

const JSON: &str = "application/json";

/// The most pages a branch or repository listing reads.
const MAX_PAGES: usize = 40;

/// Asked for per page; the host clamps it to its `MAX_RESPONSE_ITEMS`, 50 by
/// default, and the `Link` header says where the next page is.
const PAGE_SIZE: usize = 50;

/// Forgejo's REST repository reads, on one host.
pub struct ForgejoSourceControl {
    client: ForgejoClient,
    archive_timeout: Duration,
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
struct Branch {
    commit: BranchCommit,
}

#[derive(Deserialize)]
struct BranchCommit {
    id: String,
}

/// A 404 on a head read proves nothing about the branch: the host answers a
/// repository the credential cannot see the same way.
fn absent(repo: &SourceControlRepo) -> SourceControlError {
    SourceControlError::Status {
        label: "Forgejo",
        status: 404,
        body: format!("no such branch or repository visible: {repo}"),
    }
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
    owner: Option<Owner>,
    default_branch: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct SearchPage {
    #[serde(default)]
    data: Vec<ListedRepo>,
}

impl From<ListedRepo> for OrganizationRepository {
    fn from(repo: ListedRepo) -> Self {
        Self {
            name: repo.name,
            html_url: repo.html_url,
            archived: repo.archived,
            owner_login: repo.owner.map(|owner| owner.login),
            // Forgejo reports an empty repository's default as `""`.
            default_branch: repo.default_branch.filter(|branch| !branch.is_empty()),
            description: repo.description.filter(|text| !text.is_empty()),
        }
    }
}

impl ForgejoSourceControl {
    /// An archive read is bounded by `archive_timeout` rather than the
    /// client's total timeout.
    pub fn new(client: ForgejoClient, archive_timeout: Duration) -> Self {
        Self {
            client,
            archive_timeout,
        }
    }

    fn with_ref(url: String, git_ref: Option<&str>) -> String {
        match git_ref {
            Some(git_ref) => format!("{url}?ref={}", urlencoding::encode(git_ref)),
            None => url,
        }
    }

    /// The repositories of `account`, an `orgs/{name}` or `users/{name}`
    /// path; `None` on a 404.
    async fn list_repos(
        &self,
        account: &str,
        token: &str,
    ) -> Result<Option<Vec<ListedRepo>>, SourceControlError> {
        let url = format!(
            "{}/api/v1/{account}/repos?limit={PAGE_SIZE}",
            base_url(self.client.host())
        );
        self.client
            .rest()
            .get_pages(&url, JSON, Some(token), MAX_PAGES)
            .await
    }

    /// Every repository `token` can read on the host, filtered to `owner`'s.
    /// Search answers a bare `read:repository` token, which the account
    /// listings refuse.
    async fn search_owner_repos(
        &self,
        owner: &str,
        token: &str,
    ) -> Result<Vec<ListedRepo>, SourceControlError> {
        let base = format!(
            "{}/api/v1/repos/search?limit={PAGE_SIZE}",
            base_url(self.client.host())
        );
        let mut repos = Vec::new();
        let mut complete = false;
        for page in 1..=MAX_PAGES {
            let url = format!("{base}&page={page}");
            let found: Option<SearchPage> =
                self.client.rest().get_json(&url, JSON, Some(token)).await?;
            let batch = found.map_or_else(Vec::new, |found| found.data);
            // Not `< PAGE_SIZE`: the host may clamp `limit` lower.
            if batch.is_empty() {
                complete = true;
                break;
            }
            repos.extend(batch.into_iter().filter(|repo| {
                repo.owner
                    .as_ref()
                    .is_some_and(|o| o.login.eq_ignore_ascii_case(owner))
            }));
        }
        if !complete {
            warn!(
                provider = "Forgejo",
                first = %base,
                max_pages = MAX_PAGES,
                owner,
                "Listing truncated at its page limit"
            );
        }
        Ok(repos)
    }
}

#[async_trait]
impl SourceControl for ForgejoSourceControl {
    async fn repository_readable(
        &self,
        repo: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<bool, SourceControlError> {
        let found: Option<serde_json::Value> = self
            .client
            .rest()
            .get_json(&repo_api(repo), JSON, token)
            .await?;
        Ok(found.is_some())
    }

    async fn list_directory(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        git_ref: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SourceControlError> {
        let url = Self::with_ref(format!("{}/contents/{path}", repo_api(repo)), git_ref);
        let entries: Option<Vec<ContentEntry>> =
            self.client.rest().get_json(&url, JSON, token).await?;
        Ok(entries.map(|entries| {
            entries
                .into_iter()
                .map(|entry| DirectoryEntry {
                    name: entry.name,
                    kind: match entry.entry_type.as_str() {
                        "file" => DirectoryEntryKind::File,
                        "dir" => DirectoryEntryKind::Directory,
                        "symlink" => DirectoryEntryKind::Symlink,
                        _ => DirectoryEntryKind::Other,
                    },
                })
                .collect()
        }))
    }

    async fn symlink_target(
        &self,
        repo: &SourceControlRepo,
        path: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        let link: Option<SymlinkObject> = self
            .client
            .rest()
            .get_json(&format!("{}/contents/{path}", repo_api(repo)), JSON, token)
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
        // The contents object carries the file base64-encoded, so the raw
        // endpoint is the one that answers with the file itself.
        let url = Self::with_ref(format!("{}/raw/{path}", repo_api(repo)), git_ref);
        self.client.rest().get_text(&url, "*/*", token).await
    }

    async fn branch_head(
        &self,
        repo: &SourceControlRepo,
        branch: Option<&str>,
        token: Option<&str>,
    ) -> Result<String, SourceControlError> {
        let branch = match branch {
            Some(branch) => branch.to_string(),
            None => self
                .default_branch(repo, token)
                .await?
                .ok_or_else(|| absent(repo))?,
        };
        // Forgejo routes the branch as a wildcard, so a `/` in its name stays.
        let encoded: Vec<_> = branch.split('/').map(urlencoding::encode).collect();
        let url = format!("{}/branches/{}", repo_api(repo), encoded.join("/"));
        let found: Option<Branch> = self.client.rest().get_json(&url, JSON, token).await?;
        Ok(found
            .ok_or_else(|| absent(repo))?
            .commit
            .id
            .trim()
            .to_string())
    }

    async fn default_branch(
        &self,
        repo: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        let metadata: Option<RepoMetadata> = self
            .client
            .rest()
            .get_json(&repo_api(repo), JSON, token)
            .await?;
        Ok(metadata.and_then(|metadata| metadata.default_branch))
    }

    async fn archive(
        &self,
        repo: &SourceControlRepo,
        version: &str,
        token: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, SourceControlError> {
        self.client
            .rest()
            .get_bytes(
                &format!("{}/archive/{version}.tar.gz", repo_api(repo)),
                "*/*",
                token,
                Some(self.archive_timeout),
                ("archive", max_bytes),
            )
            .await
    }

    async fn list_branches(
        &self,
        repo: &SourceControlRepo,
        token: &str,
    ) -> Result<BranchList, SourceControlError> {
        let root = repo_api(repo);
        let branches: Vec<Named> = self
            .client
            .rest()
            .get_pages(
                &format!("{root}/branches?limit={PAGE_SIZE}"),
                JSON,
                Some(token),
                MAX_PAGES,
            )
            .await?
            .ok_or_else(|| SourceControlError::RepositoryForbidden {
                host: repo.host().to_string(),
                owner: repo.owner().to_string(),
                repo: repo.name().to_string(),
            })?;
        // Best effort: the listing is the answer, the default only orders it.
        let default_branch = match self
            .client
            .rest()
            .get_json::<RepoMetadata>(&root, JSON, Some(token))
            .await
        {
            Ok(metadata) => metadata.and_then(|metadata| metadata.default_branch),
            Err(e) => {
                warn!(repository = %repo, error = %e, "Forgejo repo metadata unreadable");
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
        self.client
            .check_repo_access(token, repo.owner(), repo.name())
            .await
            .map_err(crate::driver::access_error)
    }

    /// Reads `/orgs/{owner}/repos`, else `/users/{owner}/repos`, else
    /// `/repos/search`. A token without `read:organization` or `read:user`
    /// gets 403 on the account listings, so it falls through to search. Each
    /// lists every repository `token` can read, private ones included.
    async fn list_owner_repositories(
        &self,
        owner: &str,
        token: &str,
    ) -> Result<OrganizationListing, SourceControlError> {
        let encoded = urlencoding::encode(owner);
        let mut repos = None;
        let mut refused = false;
        for account in [format!("orgs/{encoded}"), format!("users/{encoded}")] {
            match self.list_repos(&account, token).await {
                Ok(Some(found)) => {
                    repos = Some(found);
                    break;
                }
                Ok(None) => {}
                Err(SourceControlError::Unauthorized { status: 403, .. }) => refused = true,
                Err(e) => return Err(e),
            }
        }
        let repos = match repos {
            Some(repos) => repos,
            None if refused => self.search_owner_repos(owner, token).await?,
            None => {
                return Err(SourceControlError::Status {
                    label: "Forgejo",
                    status: 404,
                    body: format!("no Forgejo account {owner} visible"),
                });
            }
        };
        Ok(OrganizationListing {
            repositories: repos.into_iter().map(Into::into).collect(),
            complete: true,
        })
    }

    async fn owner_repository(
        &self,
        owner: &str,
        name: &str,
        token: &str,
    ) -> Result<Option<OrganizationRepository>, SourceControlError> {
        let url = format!(
            "{}/api/v1/repos/{}/{}",
            base_url(self.client.host()),
            urlencoding::encode(owner),
            urlencoding::encode(name)
        );
        let repo: Option<ListedRepo> = self.client.rest().get_json(&url, JSON, Some(token)).await?;
        Ok(repo.map(Into::into))
    }
}
