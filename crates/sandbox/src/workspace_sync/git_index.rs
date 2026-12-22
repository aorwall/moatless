//! Bringing restored git indexes back in line with the files on disk.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use futures::future::join_all;
use tracing::{info, warn};

use crate::files::git::{discover_git_repos, is_git_repository};
use crate::git_command;

/// A refresh hashes every tracked file once; a large checkout takes seconds.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(120);

/// Refresh the cached stat data in the index of every repository in
/// `workspace_dir`: the root, if it is one, and each first-level checkout.
///
/// A restore writes every file with a new inode and ctime, so no index entry
/// matches its file. Lock-free reads (`GIT_OPTIONAL_LOCKS=0`, plumbing such as
/// the review surface's `diff-index`) never store a refresh, so each one
/// re-reads every tracked file: seconds per `review.getDiffPreview` and
/// `vcs.refreshStatus` call. Takes `index.lock`, so call before the agent runs.
pub async fn refresh_git_indexes(workspace_dir: &str) {
    let mut repos: Vec<String> = discover_git_repos(workspace_dir)
        .await
        .into_iter()
        .map(|repo| repo.abs_path)
        .collect();
    if is_git_repository(workspace_dir).await {
        repos.push(workspace_dir.to_string());
    }
    let started = Instant::now();
    join_all(repos.iter().map(|repo| refresh_index(repo))).await;
    if !repos.is_empty() {
        info!(
            repos = repos.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "Refreshed git index stat data"
        );
    }
}

/// `update-index --refresh` exits 1 whenever a file really changed, which is
/// the normal state of a task's tree, so only a spawn failure or timeout warns.
async fn refresh_index(repo_dir: &str) {
    let spawned = git_command::for_checkout(repo_dir)
        .await
        .and_then(|mut command| {
            command
                .args(["update-index", "-q", "--refresh"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
        });
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            warn!(dir = %repo_dir, %error, "git index refresh did not run");
            return;
        }
    };
    if tokio::time::timeout(REFRESH_TIMEOUT, child.wait())
        .await
        .is_err()
    {
        // A SIGKILLed `update-index` leaves `index.lock`, failing every later
        // `git add`/`git commit` with "File exists". `kill` waits for the exit,
        // so the lock is removed only once nothing can write it again.
        let _ = child.kill().await;
        let _ = tokio::fs::remove_file(Path::new(repo_dir).join(".git/index.lock")).await;
        warn!(dir = %repo_dir, "git index refresh timed out; removed its index.lock");
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    fn committed_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        git(dir, &["add", "."]);
        git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
    }

    /// Stands in for a restore: the content is unchanged, the stat data is not.
    fn restat(file: &Path) {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
    }

    #[tokio::test]
    async fn a_restored_checkout_stops_reading_as_changed_to_lock_free_plumbing() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        committed_repo(&repo);
        restat(&repo.join("a.txt"));
        restat(&repo.join("b.txt"));
        assert_eq!(
            git(&repo, &["diff-index", "--name-only", "HEAD"])
                .lines()
                .count(),
            2
        );
        // A lock-free `status` hashes the files but stores nothing.
        git(&repo, &["status", "--porcelain"]);
        assert_eq!(
            git(&repo, &["diff-index", "--name-only", "HEAD"])
                .lines()
                .count(),
            2
        );

        refresh_git_indexes(tmp.path().to_str().unwrap()).await;

        assert_eq!(git(&repo, &["diff-index", "--name-only", "HEAD"]), "");
    }

    #[tokio::test]
    async fn a_real_change_survives_the_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        committed_repo(tmp.path());
        restat(&tmp.path().join("a.txt"));
        std::fs::write(tmp.path().join("b.txt"), "changed\n").unwrap();

        refresh_git_indexes(tmp.path().to_str().unwrap()).await;

        assert_eq!(
            git(tmp.path(), &["diff-index", "--name-only", "HEAD"]),
            "b.txt\n"
        );
    }

    /// A fork restores its source Task's `.git/config`, so the refresh is the
    /// first `git` to read what another Task's agent wrote.
    #[tokio::test]
    async fn the_refresh_runs_no_command_the_checkout_s_config_names() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        committed_repo(&repo);
        let marker = tmp.path().join("marker");
        let hook = tmp.path().join("hook.sh");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        git(&repo, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
        restat(&repo.join("a.txt"));

        refresh_git_indexes(tmp.path().to_str().unwrap()).await;

        assert!(!marker.exists());
        git(&repo, &["update-index", "-q", "--refresh"]);
        assert!(marker.exists(), "the planted hook would run unhardened");
    }
}
