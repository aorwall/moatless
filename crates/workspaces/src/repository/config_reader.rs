//! Repository file reads for the `.moatless/` config sync, through the source
//! control driver of the host a remote names.
//!
//! The `.moatless/` file schemas and the git→workspace sync live in
//! `crate::workspace::git_sync`.

use moatless_ports::source_control::{SourceControlDriver, SourceControlError};
use moatless_source_control::SourceControlDrivers;
use moatless_types::source_control::SourceControlRepo;
use std::sync::Arc;
use tracing::{debug, warn};

use super::error::RepositoryError;
use crate::repository::remote::require_host_repo;
use moatless_workspace_types::repository::RepositoryRemote;

/// A driver failure as a repository error, keeping the host's own message.
pub(crate) fn provider_error(e: SourceControlError) -> RepositoryError {
    match e {
        SourceControlError::Unsupported { .. } | SourceControlError::UnsupportedVersion { .. } => {
            RepositoryError::BadRequest(e.to_string())
        }
        SourceControlError::RepositoryForbidden { .. } => RepositoryError::Forbidden(e.to_string()),
        other => RepositoryError::ProviderError(other.to_string()),
    }
}

/// The driver serving `remote`'s host, and the repository it names there.
async fn driver_for<'a>(
    drivers: &SourceControlDrivers,
    remote: &'a RepositoryRemote,
) -> Result<(Arc<SourceControlDriver>, &'a SourceControlRepo), RepositoryError> {
    let repo = require_host_repo(remote)?;
    let driver = drivers.for_repo(repo).await.map_err(provider_error)?;
    Ok((driver, repo))
}

/// A repository file's contents, `Ok(None)` when it is absent.
pub(crate) async fn fetch_provider_file(
    drivers: &SourceControlDrivers,
    remote: &RepositoryRemote,
    path: &str,
    branch: Option<&str>,
    token: Option<&str>,
) -> Result<Option<String>, RepositoryError> {
    let (driver, repo) = driver_for(drivers, remote).await?;
    let file = driver
        .source_control
        .read_file(repo, path, branch, token)
        .await
        .map_err(provider_error)?;
    if file.is_none() {
        debug!("No {path} found in {}", remote.url);
    }
    Ok(file)
}

/// Cheap best-effort check for whether a repo ships a `.moatless/` directory.
///
/// Gates the automatic config sync on task start. Fails open: only a definitive
/// absence returns `false`, so a host that cannot list a directory, or any
/// error, still attempts the sync rather than silently skipping a repo.
pub async fn moatless_dir_exists(
    drivers: &SourceControlDrivers,
    remote: &RepositoryRemote,
    branch: Option<&str>,
    token: Option<&str>,
) -> bool {
    let Some(repo) = remote.host_repo.as_ref() else {
        return true;
    };
    let listed = match drivers.for_repo(repo).await {
        Ok(driver) => {
            driver
                .source_control
                .list_directory(repo, ".moatless", branch, token)
                .await
        }
        Err(e) => Err(e),
    };
    match listed {
        Ok(entries) => entries.is_some(),
        Err(SourceControlError::Unsupported { .. }) => true,
        Err(e) => {
            warn!(error = %e, "Failed to probe .moatless directory; assuming present");
            true
        }
    }
}

/// The commit sha `branch` (the default branch when `None`) points at.
///
/// A 404 is an error, not an absence: a host answers 404 for a private
/// repository the credential cannot see, so it proves nothing about the branch.
pub(crate) async fn branch_head(
    drivers: &SourceControlDrivers,
    remote: &RepositoryRemote,
    branch: Option<&str>,
    token: Option<&str>,
) -> Result<String, RepositoryError> {
    let (driver, repo) = driver_for(drivers, remote).await?;
    driver
        .source_control
        .branch_head(repo, branch, token)
        .await
        .map_err(provider_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_workspace_types::repository::SourceControlProviderKind;

    #[tokio::test]
    async fn moatless_dir_exists_fails_open_where_no_listing_is_served() {
        // GitLab lists no directory, and a self-hosted GitLab has no driver at
        // all: the gate must not skip either.
        let drivers = crate::fake_github::drivers("http://127.0.0.1:9");
        for url in [
            "https://gitlab.com/x/y.git",
            "https://gitlab.example.com/x/y.git",
        ] {
            assert!(
                moatless_dir_exists(
                    &drivers,
                    &crate::repository::remote::resolve_remote(
                        Some(SourceControlProviderKind::Gitlab),
                        url.to_string()
                    ),
                    None,
                    None,
                )
                .await
            );
        }
    }
}
