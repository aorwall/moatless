//! The palette's "Diagnose a problem": which Workspace the thread runs in, and
//! the message its composer starts from. The playbook is the
//! `diagnose-moatless` skill in `.agents/skills`, which that Workspace's
//! `moatless` checkout holds.

use crate::dao::ConversationDao;
use crate::workspace_listing::WorkspaceListing;
use moatless_types::access_control::ScopeContext;
use serde::Deserialize;
use tracing::warn;

/// The Workspaces a diagnosis runs in. Each holds the `moatless` and `t3code`
/// repositories, or the agent clones the missing one.
#[derive(Debug, Clone, Default)]
pub(crate) struct DiagnoseWorkspaces {
    /// See [`moatless_types::ui_rpc::T3UiRpcConfig::diagnose_workspace`].
    pub(crate) everyone: Option<String>,
    /// See [`moatless_types::ui_rpc::T3UiRpcConfig::diagnose_admin_workspace`].
    pub(crate) admins: Option<String>,
}

/// The `server.prepareTriage` payload; `threadId` is the fork's addition.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrepareTriageInput {
    #[serde(default)]
    client: ClientMetadata,
    pub(crate) thread_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientMetadata {
    app_version: Option<String>,
    browser: Option<String>,
    os: Option<String>,
}

/// The Workspace this viewer's diagnosis runs in, or `None` when none is
/// configured that they may read.
///
/// An admin gets `admins` first. Its sandbox profile may hold cluster rights,
/// so a non-admin never does, even one who can read that Workspace.
pub(crate) async fn workspace(
    workspaces: &dyn WorkspaceListing,
    viewer: &ScopeContext,
    configured: &DiagnoseWorkspaces,
) -> Result<Option<String>, sqlx::Error> {
    let admins = configured.admins.as_ref().filter(|_| viewer.is_admin);
    let wanted: Vec<&String> = admins.into_iter().chain(&configured.everyone).collect();
    if wanted.is_empty() {
        return Ok(None);
    }
    let listed = workspaces.list_readable_including(viewer, &[]).await?;
    Ok(wanted
        .into_iter()
        .find(|id| {
            listed.iter().any(|listed| {
                listed.readable && !listed.workspace.deleted && listed.workspace.id == **id
            })
        })
        .cloned())
}

/// `requested` when this viewer can read that Task, so a draft never names one
/// they cannot. A failed check counts as unreadable.
pub(crate) async fn nameable_thread<'a>(
    conversations: &dyn ConversationDao,
    viewer: &ScopeContext,
    requested: Option<&'a str>,
) -> Option<&'a str> {
    let thread_id = requested?;
    match conversations.can_read_conversation(viewer, thread_id).await {
        Ok(readable) => readable.then_some(thread_id),
        Err(error) => {
            warn!(%error, thread_id, "T3 diagnosis could not check its thread");
            None
        }
    }
}

/// The composer text a diagnosis starts from.
///
/// It names the playbook's path beside the skill because upstream's mobile app
/// opens this text in the scratch Workspace, which holds no such skill.
///
/// `thread_id` is one [`nameable_thread`] returned.
pub(crate) fn prompt(
    input: &PrepareTriageInput,
    thread_id: Option<&str>,
    contract_version: &str,
    backend_commit: Option<&str>,
) -> String {
    let client = &input.client;
    let version = client.app_version.as_deref().unwrap_or("unknown version");
    let runs_on: Vec<&str> = [client.browser.as_deref(), client.os.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    let runs_on = if runs_on.is_empty() {
        String::new()
    } else {
        format!(" ({})", runs_on.join(", "))
    };
    let commit = backend_commit.unwrap_or("unknown, a local build");
    let thread = thread_id.map_or_else(
        || "none was open".to_string(),
        |thread_id| format!("`{thread_id}`"),
    );
    format!(
        "$diagnose-moatless\n\n\
         - Web client: {version}{runs_on}\n\
         - Backend: commit {commit}, T3 contract {contract_version}\n\
         - Thread with the problem: {thread}\n\
         - Playbook: `.agents/skills/diagnose-moatless/SKILL.md` in the `moatless` repository \
         (`moat repos clone moatless` when it is not checked out)\n\n\
         What went wrong: "
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_listing::MockWorkspaceListing;
    use moatless_workspaces::test_support::make_workspace_row;
    use moatless_workspaces::workspace::models::ListedWorkspace;

    async fn chosen(viewer: ScopeContext, readable: &'static [&'static str]) -> Option<String> {
        let mut workspaces = MockWorkspaceListing::new();
        workspaces
            .expect_list_readable_including()
            .returning(move |_, _| {
                Ok(readable
                    .iter()
                    .map(|id| ListedWorkspace {
                        workspace: make_workspace_row(id, "user-1"),
                        readable: true,
                        checkouts: Vec::new(),
                    })
                    .collect())
            });
        let configured = DiagnoseWorkspaces {
            everyone: Some("shared".into()),
            admins: Some("admin".into()),
        };
        workspace(&workspaces, &viewer, &configured)
            .await
            .expect("a listing")
    }

    #[tokio::test]
    async fn only_an_admin_runs_in_the_admin_workspace() {
        let admin = || ScopeContext::admin("user-1");
        let user = || ScopeContext::user("user-1");
        let both: &[&str] = &["admin", "shared"];

        assert_eq!(chosen(admin(), both).await.as_deref(), Some("admin"));
        assert_eq!(chosen(user(), both).await.as_deref(), Some("shared"));
        assert_eq!(
            chosen(admin(), &["shared"]).await.as_deref(),
            Some("shared")
        );
        assert_eq!(chosen(user(), &["admin"]).await, None);
    }
}
