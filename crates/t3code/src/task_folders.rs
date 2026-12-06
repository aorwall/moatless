//! A multi-repository Workspace as the contract's tracked folders and task
//! folders (`trackedFolders`, `workspace.listFolders`, `workspace.taskFolder`).
//!
//! A sandbox clones each repository to `WORKSPACE_DIR/<mount_name>` and a
//! conversation's nominal worktree stands for `WORKSPACE_DIR`, so a task folder
//! is that worktree, a plain folder, with each repository one segment below it.
//! Everything here is read from the Workspace's stored placements, so a stopped
//! sandbox answers the same; a Workspace placing one repository has neither.

use serde_json::{Value, json};

use crate::dao::ConversationDao;
use crate::nominal_path;
use crate::workspace_listing::WorkspaceListing;
use moatless_types::access_control::ScopeContext;
use moatless_workspaces::workspace::models::PlacedCheckout;

/// The most folders the contract's `ProjectTrackedFolders` accepts
/// (`PROJECT_TRACKED_FOLDERS_MAX`); a longer list fails the whole listing.
const TRACKED_FOLDERS_MAX: usize = 64;

/// Why a task folder could not be read.
#[derive(Debug)]
pub enum TaskFolderError {
    /// Missing or unreadable, deliberately alike so a Task id cannot be probed.
    Unavailable,
    Database(sqlx::Error),
}

impl From<sqlx::Error> for TaskFolderError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// A project's `trackedFolders`, or `None` for a Workspace that is a single
/// checkout, which the contract represents by leaving the field out.
pub(crate) fn tracked_folders(workspace_id: &str, checkouts: &[PlacedCheckout]) -> Option<Value> {
    if checkouts.len() < 2 {
        return None;
    }
    let folders: Vec<Value> = checkouts
        .iter()
        .take(TRACKED_FOLDERS_MAX)
        .map(|checkout| {
            json!({
                "path": nominal_path::repository_root(workspace_id, &checkout.mount_name),
                "name": checkout.mount_name,
                // A placement is configuration the person changes in Moatless,
                // not here, as a discovered folder is the server's to keep.
                "discovered": true,
            })
        })
        .collect();
    Some(Value::Array(folders))
}

/// `workspace.listFolders`: every repository the Workspace places, empty for
/// one the viewer cannot read.
pub(crate) async fn list_folders(
    workspaces: &dyn WorkspaceListing,
    viewer: &ScopeContext,
    workspace_id: &str,
) -> Result<Value, sqlx::Error> {
    let checkouts = workspaces.checkouts(viewer, workspace_id).await?;
    let folders: Vec<Value> = checkouts
        .iter()
        .map(|checkout| {
            json!({
                "name": checkout.mount_name,
                "path": nominal_path::repository_root(workspace_id, &checkout.mount_name),
                "state": "git",
                "discovered": true,
            })
        })
        .collect();
    Ok(json!({ "folders": folders }))
}

/// `workspace.taskFolder` for a conversation's worktree or any path inside it:
/// `{ taskFolder: null }` unless its Workspace places several repositories.
pub(crate) async fn task_folder(
    conversations: &dyn ConversationDao,
    workspaces: &dyn WorkspaceListing,
    viewer: &ScopeContext,
    worktree_path: &str,
) -> Result<Value, TaskFolderError> {
    let (task_id, _) =
        nominal_path::split_worktree_path(worktree_path).ok_or(TaskFolderError::Unavailable)?;
    let conversation = conversations
        .readable_by_id(viewer, task_id)
        .await?
        .ok_or(TaskFolderError::Unavailable)?;
    let Some(workspace_id) = conversation.workspace_id else {
        return Ok(json!({ "taskFolder": null }));
    };
    let checkouts = workspaces.checkouts(viewer, &workspace_id).await?;
    Ok(json!({
        "taskFolder": describe(&conversation.task_id, &workspace_id, &checkouts),
    }))
}

/// The task folder of `task_id`, or `Null` for a single checkout.
fn describe(task_id: &str, workspace_id: &str, checkouts: &[PlacedCheckout]) -> Value {
    if checkouts.len() < 2 {
        return Value::Null;
    }
    let root = nominal_path::nominal_worktree(task_id);
    let project_root = nominal_path::nominal_root(workspace_id);
    let repositories: Vec<Value> = checkouts
        .iter()
        .map(|checkout| {
            json!({
                "repositoryPath": nominal_path::repository_root(workspace_id, &checkout.mount_name),
                "worktreePath": nominal_path::repository_worktree(task_id, &checkout.mount_name),
                "name": checkout.mount_name,
            })
        })
        .collect();
    json!({
        "root": root,
        "projectId": workspace_id,
        "projectRoot": project_root,
        // `root` stands in for the project folder: `<projectRoot>/<mount>` is
        // `<root>/<mount>` in this conversation.
        "anchor": project_root,
        "projectPath": root,
        // `WORKSPACE_DIR` holds the clones and is no repository itself.
        "projectIsWorktree": false,
        "repositories": repositories,
    })
}

/// The checkout cloned to `repository` in the conversation's Workspace, read
/// from stored placements; `None` when it places none there or is unreadable.
pub(crate) async fn placed_checkout(
    conversations: &dyn ConversationDao,
    workspaces: &dyn WorkspaceListing,
    viewer: &ScopeContext,
    task_id: &str,
    repository: &str,
) -> Result<Option<PlacedCheckout>, sqlx::Error> {
    let Some(workspace_id) = conversations
        .readable_by_id(viewer, task_id)
        .await?
        .and_then(|conversation| conversation.workspace_id)
    else {
        return Ok(None);
    };
    Ok(workspaces
        .checkouts(viewer, &workspace_id)
        .await?
        .into_iter()
        .find(|checkout| checkout.mount_name == repository))
}

/// Whether `remote_url` is the repository a binding names as `owner/repo`.
///
/// Compared on the URL's last two path segments, case-folded, so an `https`
/// and an `ssh` remote of one repository both match.
pub(crate) fn remote_is(remote_url: &str, owner_repo: &str) -> bool {
    let remote = remote_url.trim().trim_end_matches('/');
    let remote = remote.strip_suffix(".git").unwrap_or(remote);
    let mut segments = remote.rsplit(['/', ':']);
    let (Some(name), Some(owner)) = (segments.next(), segments.next()) else {
        return false;
    };
    format!("{owner}/{name}").eq_ignore_ascii_case(owner_repo.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(mount_name: &str, is_primary: bool) -> PlacedCheckout {
        PlacedCheckout {
            repository_id: format!("repo-{mount_name}"),
            name: mount_name.to_string(),
            mount_name: mount_name.to_string(),
            remote_url: format!("https://github.com/acme/{mount_name}.git"),
            is_primary,
        }
    }

    /// One repository is a single checkout, which the contract leaves
    /// untracked; several each sit at their clone directory under the root.
    #[test]
    fn only_a_workspace_placing_several_repositories_tracks_folders() {
        assert_eq!(tracked_folders("ws-1", &[checkout("api", true)]), None);
        let tracked = tracked_folders("ws-1", &[checkout("api", true), checkout("web", false)])
            .expect("two repositories are tracked");
        assert_eq!(
            tracked,
            json!([
                { "path": "/moatless/workspaces/ws-1/api", "name": "api", "discovered": true },
                { "path": "/moatless/workspaces/ws-1/web", "name": "web", "discovered": true },
            ])
        );
    }

    /// The task folder is the worktree the thread already reports, and each
    /// repository's `worktreePath` is the `cwd` the per-repository reads take.
    #[test]
    fn a_task_folder_places_each_repository_one_segment_below_the_worktree() {
        let folder = describe(
            "task-1",
            "ws-1",
            &[checkout("api", true), checkout("web", false)],
        );
        assert_eq!(folder["root"], "/moatless/tasks/task-1");
        assert_eq!(folder["projectPath"], "/moatless/tasks/task-1");
        assert_eq!(folder["anchor"], "/moatless/workspaces/ws-1");
        assert_eq!(folder["projectIsWorktree"], false);
        assert_eq!(
            folder["repositories"][1],
            json!({
                "repositoryPath": "/moatless/workspaces/ws-1/web",
                "worktreePath": "/moatless/tasks/task-1/web",
                "name": "web",
            })
        );
        assert_eq!(
            nominal_path::checkout_from_cwd(
                folder["repositories"][1]["worktreePath"]
                    .as_str()
                    .expect("a path")
            ),
            Some(("task-1", Some("web")))
        );
        assert_eq!(
            describe("task-1", "ws-1", &[checkout("api", true)]),
            Value::Null
        );
    }

    #[test]
    fn a_binding_matches_its_remote_over_https_or_ssh() {
        assert!(remote_is("https://github.com/Acme/API.git", "acme/api"));
        assert!(remote_is("git@github.com:acme/api.git", "acme/api"));
        assert!(remote_is("https://git.example.com/acme/api/", "acme/api"));
        assert!(!remote_is("https://github.com/acme/web.git", "acme/api"));
        assert!(!remote_is("api", "acme/api"));
    }
}
