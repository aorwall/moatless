//! The `.moatless/loops/` directory of a repository, read through the source
//! control driver of the host it lives on.
//!
//! Lists `.moatless/loops/` and reads each `LOOP.md`; an absent directory in a
//! visible repository means "no loops" and returns an empty vector. Which
//! hosts Loops are synchronized from is decided by the caller.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::try_join_all;
use moatless_ports::source_control::{DirectoryEntryKind, SourceControlError};
use moatless_source_control::SourceControlDrivers;
use tracing::debug;

use super::error::LoopError;
use moatless_workspace_types::repository::RepositoryRemote;

/// Repo-relative directory that holds committed loops.
const LOOPS_PREFIX: &str = ".moatless/loops";

/// Raw `LOOP.md` content plus its enclosing directory name, so callers can
/// parse frontmatter themselves and use the directory name as the loop's stable
/// key.
#[derive(Debug, Clone)]
pub struct FetchedLoopFile {
    pub dir_name: String,
    pub content: String,
}

/// Abstraction over the host read so loop sync can be unit-tested with a
/// hand-rolled stub.
#[async_trait]
pub trait LoopFetcher: Send + Sync {
    async fn fetch_loop_files(
        &self,
        remote: &RepositoryRemote,
        token: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<FetchedLoopFile>, LoopError>;
}

/// [`LoopFetcher`] over every host a source control driver reads.
pub struct DriverLoopFetcher {
    drivers: Arc<SourceControlDrivers>,
}

impl DriverLoopFetcher {
    pub fn new(drivers: Arc<SourceControlDrivers>) -> Self {
        Self { drivers }
    }
}

/// A driver failure as a loop error: a refused credential asks for one.
fn loop_error(e: SourceControlError, git_url: &str) -> LoopError {
    match e {
        SourceControlError::Unauthorized { .. } => LoopError::AuthRequired {
            git_url: git_url.to_string(),
        },
        other => LoopError::Fetch {
            git_url: git_url.to_string(),
            message: other.to_string(),
        },
    }
}

#[async_trait]
impl LoopFetcher for DriverLoopFetcher {
    async fn fetch_loop_files(
        &self,
        remote: &RepositoryRemote,
        token: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<FetchedLoopFile>, LoopError> {
        let remote_url = remote.url.as_str();
        let error = |e| loop_error(e, remote_url);
        let repo = remote.host_repo.as_ref().ok_or_else(|| LoopError::Fetch {
            git_url: remote_url.to_string(),
            message: "repository has no resolved source control host".to_string(),
        })?;
        let driver = self.drivers.for_repo(repo).await.map_err(error)?;
        let source_control = driver.source_control.as_ref();

        let Some(entries) = source_control
            .list_directory(repo, LOOPS_PREFIX, branch, token)
            .await
            .map_err(error)?
        else {
            // A host answers 404 for a repository the credential cannot see
            // too, and an empty answer removes every synced Loop: confirm the
            // repository is visible before reading the 404 as "no Loops".
            if !source_control
                .repository_readable(repo, token)
                .await
                .map_err(error)?
            {
                return Err(LoopError::Fetch {
                    git_url: remote_url.to_string(),
                    message: "repository not visible with the credential presented".to_string(),
                });
            }
            debug!(remote_url, "No .moatless/loops directory on remote");
            return Ok(Vec::new());
        };

        let fetches = entries
            .into_iter()
            .filter(|e| e.kind == DirectoryEntryKind::Directory)
            .map(|entry| async move {
                let content = source_control
                    .read_file(
                        repo,
                        &format!("{LOOPS_PREFIX}/{}/LOOP.md", entry.name),
                        branch,
                        token,
                    )
                    .await
                    .map_err(error)?;
                Ok::<FetchedLoopFile, LoopError>(FetchedLoopFile {
                    dir_name: entry.name,
                    // A directory without LOOP.md is still present. Returning
                    // empty content lets the parser classify it as malformed
                    // without turning it into a confirmed removal.
                    content: content.unwrap_or_default(),
                })
            });

        try_join_all(fetches).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubFetcher {
        files: Vec<FetchedLoopFile>,
    }

    #[async_trait]
    impl LoopFetcher for StubFetcher {
        async fn fetch_loop_files(
            &self,
            _remote: &RepositoryRemote,
            _token: Option<&str>,
            _branch: Option<&str>,
        ) -> Result<Vec<FetchedLoopFile>, LoopError> {
            Ok(self.files.clone())
        }
    }

    #[tokio::test]
    async fn stub_returns_injected_files() {
        let stub = StubFetcher {
            files: vec![FetchedLoopFile {
                dir_name: "java-review".into(),
                content: "---\non: github_pr\n---\n".into(),
            }],
        };
        let files = stub
            .fetch_loop_files(
                &RepositoryRemote {
                    url: "https://github.com/x/y.git".to_string(),
                    host_repo: Some(
                        moatless_workspace_types::repository::SourceControlRepo::github("x", "y"),
                    ),
                },
                None,
                Some("main"),
            )
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].dir_name, "java-review");
    }
}
