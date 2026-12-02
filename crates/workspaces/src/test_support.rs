// This module compiles only for test builds or downstream test tiers
// (`feature = "test-support"`), never shipping, so the seeder's `.expect()`
// calls are test scaffolding — allowed here since the crate-level
// `#[cfg(test)]` allow doesn't cover the feature-gated build.
#![expect(clippy::expect_used, reason = "tests fail by panicking")]

//! Row factories for the workspaces band's PostgreSQL tiers.
//!
//! Gated `#[cfg(any(test, feature = "test-support"))]`, so it serves this
//! crate's own db-tests and, off `test-support`, the backend suites that seed a
//! repository or a workspace before exercising their own band.

use crate::repository::models::{Repository, RepositoryKind, SourceControlProviderKind};
use crate::workspace::models::{Workspace, WorkspaceRepo};

/// A minimal user-scoped Repository.
pub fn make_repository_row(id: &str, user_id: &str) -> Repository {
    let now = chrono::Utc::now();
    Repository {
        id: id.to_string(),
        name: format!("repo-{id}"),
        kind: RepositoryKind::Git,
        remote: Some(format!("https://github.com/test/{id}.git")).map(|url| {
            crate::repository::remote::resolve_remote(Some(SourceControlProviderKind::Github), url)
        }),
        default_branch: Some("main".to_string()),
        description: None,
        provider: Some(SourceControlProviderKind::Github),
        scope: moatless_types::access_control::Scope::User,
        owner_user_id: Some(user_id.to_string()),
        created_by: Some(user_id.to_string()),
        deleted: false,
        created_at: Some(now),
        updated_at: Some(now),
    }
}

/// A minimal user-scoped Workspace.
///
/// `kind` stays `blank` whatever placements are added. Run-config columns are
/// left empty — placement and ACL behaviour is what the store tests exercise.
pub fn make_workspace_row(id: &str, user_id: &str) -> Workspace {
    let now = chrono::Utc::now();
    Workspace {
        id: id.to_string(),
        name: format!("ws-{id}"),
        description: None,
        icon: None,
        default_model: None,
        default_effort: None,
        linear_team: None,
        kind: moatless_workspace_types::workspace::WorkspaceKind::Blank,
        docker_image: None,
        docker_access: None,
        sandbox_service_account: None,
        system_prompt: None,
        setup_commands: None,
        env_vars: None,
        scripts: None,
        resources: None,
        language_servers: None,
        network_profile: None,
        node_selector: None,
        services: None,
        source: moatless_workspace_types::workspace::WorkspaceSource::Manual,
        source_repository_id: None,
        source_key: None,
        source_config_path: None,
        run_as_user_id: None,
        scope: moatless_types::access_control::Scope::User,
        owner_user_id: Some(user_id.to_string()),
        created_by: Some(user_id.to_string()),
        deleted: false,
        created_at: Some(now),
        updated_at: Some(now),
    }
}

/// Decode a run-config JSON literal into the typed field a `Workspace` carries,
/// so a test can keep writing the shape the column stores.
pub fn run_config<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
    serde_json::from_value(value).expect("decode run-config literal")
}

/// A `workspace_repos` placement row.
pub fn make_workspace_repo_row(
    id: &str,
    workspace_id: &str,
    repository_id: &str,
    is_primary: bool,
    position: i32,
) -> WorkspaceRepo {
    WorkspaceRepo {
        id: id.to_string(),
        workspace_id: workspace_id.to_string(),
        repository_id: repository_id.to_string(),
        branch: None,
        mount_name: None,
        is_primary,
        position,
        created_at: Some(chrono::Utc::now()),
    }
}

/// Resolve a remote for cross-crate repository fixtures.
pub fn repository_remote(
    provider: Option<SourceControlProviderKind>,
    url: &str,
) -> moatless_workspace_types::repository::RepositoryRemote {
    crate::repository::remote::resolve_remote(provider, url.to_string())
}
