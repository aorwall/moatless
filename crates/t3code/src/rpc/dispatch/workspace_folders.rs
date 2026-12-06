//! Methods that describe a multi-repository Workspace's folders; see
//! [`crate::task_folders`].

use crate::authentication::viewer_scope;
use crate::oauth::Scope;
use crate::rpc::envelope::success_exit;
use crate::rpc::envelope::typed_failure_exit;
use crate::rpc::table::MethodTable;
use crate::rpc::table::Request;
use crate::task_folders;
use crate::task_folders::TaskFolderError;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tracing::error;

pub(super) fn workspace_folder_methods() -> MethodTable {
    MethodTable::new()
        .detached(
            "workspace.listFolders",
            Scope::OrchestrationRead,
            workspace_list_folders,
        )
        .detached(
            "workspace.taskFolder",
            Scope::OrchestrationRead,
            workspace_task_folder,
        )
}

/// The contract's `WorkspaceListFoldersInput`, optional so a request without
/// a project gets the typed refusal rather than a decode Die.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceListFoldersInput {
    project_id: Option<String>,
}

/// The contract's `WorkspaceTaskFolderInput`; optional for the same reason.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WorkspaceTaskFolderInput {
    worktree_path: Option<String>,
}

pub(super) async fn workspace_list_folders(
    request: Request<WorkspaceListFoldersInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let Some(project_id) = payload.project_id.filter(|id| !id.trim().is_empty()) else {
        return vec![folders_failure(&id, "A folder listing needs a projectId.")];
    };
    match task_folders::list_folders(
        state.reads.workspaces(),
        &viewer_scope(&identity),
        &project_id,
    )
    .await
    {
        Ok(folders) => vec![success_exit(&id, folders)],
        Err(cause) => {
            error!(error = %cause, user_id = %identity.user_id, "Failed to list a project's folders");
            vec![folders_failure(
                &id,
                "This project's folders could not be read.",
            )]
        }
    }
}

pub(super) async fn workspace_task_folder(
    request: Request<WorkspaceTaskFolderInput>,
) -> Vec<Value> {
    let Request {
        id,
        payload,
        state,
        identity,
        ..
    } = request;
    let worktree_path = payload.worktree_path.unwrap_or_default();
    match task_folders::task_folder(
        state.reads.conversations(),
        state.reads.workspaces(),
        &viewer_scope(&identity),
        worktree_path.trim(),
    )
    .await
    {
        Ok(folder) => vec![success_exit(&id, folder)],
        Err(TaskFolderError::Unavailable) => vec![task_folder_failure(
            &id,
            "This thread's task folder is not available.",
        )],
        Err(TaskFolderError::Database(cause)) => {
            error!(error = %cause, user_id = %identity.user_id, "Failed to read a task folder");
            vec![task_folder_failure(
                &id,
                "This thread's task folder could not be read.",
            )]
        }
    }
}

/// The contract's `WorkspaceFoldersError`; `detail` is shown to the person.
fn folders_failure(id: &crate::rpc::envelope::RequestId, detail: &str) -> Value {
    typed_failure_exit(
        id,
        json!({ "_tag": "WorkspaceFoldersError", "operation": "list", "detail": detail }),
    )
}

/// The contract's `TaskFolderError`; `detail` is shown to the person.
fn task_folder_failure(id: &crate::rpc::envelope::RequestId, detail: &str) -> Value {
    typed_failure_exit(
        id,
        json!({ "_tag": "TaskFolderError", "operation": "read", "detail": detail }),
    )
}
