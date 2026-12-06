//! Integration tests for the workspace DAO (Phase B1a).
//!
//! Covers the invariants the CRUD/composition handlers rely on:
//! - `find_by_id` / `list` access control (owner vs other vs global).
//! - `add_repo` + the partial-unique mount-name guard.
//! - `find_repos_for_workspaces` — batched placement fetch (no N+1).

use std::collections::HashMap;

use moatless_types::access_control::{Scope, ScopeContext};
use moatless_workspace_types::workspace::{WorkspaceKind, WorkspaceSource};
use sqlx::PgPool;

use crate::repository::dao::{PgRepositoryDao, RepositoryDao};
use crate::test_support::{make_repository_row, make_workspace_repo_row, make_workspace_row};
use crate::workspace::dao::{PgWorkspaceDao, WorkspaceDao};
use crate::workspace::models::{UpdateOutcome, WorkspacePatch};

/// Non-admin `ScopeContext` for a given user.
fn scope_ctx(user_id: &str) -> ScopeContext {
    ScopeContext::user(user_id)
}

async fn assert_workspace_reads(dao: &PgWorkspaceDao, ctx: &ScopeContext) {
    let listed = dao
        .list_readable_including(ctx, &["ws-other".into()])
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    let owned = listed
        .iter()
        .find(|row| row.workspace.id == "ws-owned")
        .unwrap();
    assert!(owned.readable);
    assert_eq!(owned.workspace.services, Some(vec!["grafana".into()]));
    let referenced = listed
        .iter()
        .find(|row| row.workspace.id == "ws-other")
        .unwrap();
    assert!(!referenced.readable);

    let found = dao.find_by_id("ws-owned", ctx).await.unwrap().unwrap();
    assert_eq!(found.services, owned.workspace.services);
    assert!(dao.find_by_id("ws-other", ctx).await.unwrap().is_none());
    let readable = dao.list(ctx).await.unwrap();
    assert_eq!(readable.len(), 1);
    assert_eq!(readable[0].id, "ws-owned");
    let by_repo = dao.find_by_repository("repo-1").await.unwrap();
    assert_eq!(by_repo.len(), 1);
    assert_eq!(by_repo[0].id, "ws-owned");
}

#[sqlx::test]
async fn cached_workspace_reads_survive_unrelated_column_changes(pool: PgPool) {
    let dao = PgWorkspaceDao(pool.clone());
    let mut owned = make_workspace_row("ws-owned", "user-1");
    owned.services = Some(vec!["grafana".into()]);
    dao.insert_workspace(&owned).await.unwrap();
    dao.insert_workspace(&make_workspace_row("ws-other", "user-2"))
        .await
        .unwrap();
    dao.add_repo(
        &make_workspace_repo_row("wsr-1", "ws-owned", "repo-1", true, 0),
        &scope_ctx("user-1"),
    )
    .await
    .unwrap();
    let reader = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .max_lifetime(None)
        .idle_timeout(None)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&reader)
        .await
        .unwrap();
    let dao = PgWorkspaceDao(reader.clone());
    let ctx = scope_ctx("user-1");

    for change in [
        "ALTER TABLE workspaces ADD COLUMN rollout_metadata text",
        "ALTER TABLE workspaces DROP COLUMN rollout_metadata",
    ] {
        assert_workspace_reads(&dao, &ctx).await;
        sqlx::query(change).execute(&pool).await.unwrap();
        for _ in 0..2 {
            assert_workspace_reads(&dao, &ctx).await;
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
            .fetch_one(&reader)
            .await
            .unwrap(),
        pid
    );
    reader.close().await;
}

// =========================================================================
// find_by_id_scoped / insert — access control
// =========================================================================

#[sqlx::test]
async fn insert_and_find_by_id(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    let ws = make_workspace_row("ws-1", "user-1");
    repo.insert_workspace(&ws).await.unwrap();

    let found = repo.find_by_id("ws-1", &scope_ctx("user-1")).await.unwrap();
    assert!(found.is_some());
    let found = found.unwrap();
    assert_eq!(found.id, "ws-1");
    assert_eq!(found.name, "ws-ws-1");
    assert_eq!(found.kind, WorkspaceKind::Blank);

    // A different user cannot read another user's user-scoped workspace
    // (out-of-scope reads are indistinguishable from missing → None).
    let hidden = repo.find_by_id("ws-1", &scope_ctx("user-2")).await.unwrap();
    assert!(hidden.is_none());
}

#[sqlx::test]
async fn find_by_id_scoped_hides_plain_soft_deleted(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-del", "user-1"))
        .await
        .unwrap();

    assert!(
        repo.soft_delete("ws-del", &scope_ctx("user-1"))
            .await
            .unwrap()
    );

    // Soft-deleted rows are filtered out even for the owner.
    let found = repo
        .find_by_id("ws-del", &scope_ctx("user-1"))
        .await
        .unwrap();
    assert!(found.is_none());
}

#[sqlx::test]
async fn find_and_list_keep_git_origin_tombstones_visible(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    let mut ws = make_workspace_row("ws-git-del", "user-1");
    ws.source = WorkspaceSource::Git;
    ws.source_repository_id = Some("repo-1".to_string());
    ws.source_key = Some("api".to_string());
    ws.source_config_path = Some(".moatless/workspaces.json".to_string());
    repo.insert_workspace(&ws).await.unwrap();
    // A legacy tombstone: a git Workspace a user deleted, turned `manual`.
    sqlx::query("UPDATE workspaces SET source = 'manual', deleted = true WHERE id = 'ws-git-del'")
        .execute(&pool)
        .await
        .unwrap();

    let found = repo
        .find_by_id("ws-git-del", &scope_ctx("user-1"))
        .await
        .unwrap()
        .expect("git-origin tombstone should stay addressable");
    assert_eq!(found.source, WorkspaceSource::Manual);
    assert!(found.deleted);
    assert_eq!(found.source_repository_id.as_deref(), Some("repo-1"));
    assert_eq!(found.source_key.as_deref(), Some("api"));

    let ids: Vec<String> = repo
        .list(&scope_ctx("user-1"))
        .await
        .unwrap()
        .into_iter()
        .map(|workspace| workspace.id)
        .collect();
    assert_eq!(ids, vec!["ws-git-del".to_string()]);
}

#[sqlx::test]
async fn list_scope_filtering(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());

    repo.insert_workspace(&make_workspace_row("ws-user", "user-1"))
        .await
        .unwrap();

    let mut global = make_workspace_row("ws-global", "system");
    global.scope = Scope::Global;
    global.owner_user_id = None;
    repo.insert_workspace(&global).await.unwrap();

    repo.insert_workspace(&make_workspace_row("ws-other", "user-2"))
        .await
        .unwrap();

    // user-1 sees their own workspace + the global one, but not user-2's.
    let mut ids: Vec<String> = repo
        .list(&scope_ctx("user-1"))
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["ws-global".to_string(), "ws-user".to_string()]);
}

// =========================================================================
// update / soft_delete
// =========================================================================

#[sqlx::test]
async fn update_mutates_present_fields_only(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-u", "user-1"))
        .await
        .unwrap();

    let patch = WorkspacePatch {
        name: Some("renamed".to_string()),
        description: Some(Some("a description".to_string())),
        ..Default::default()
    };
    assert_eq!(
        repo.update("ws-u", &patch, &scope_ctx("user-1"))
            .await
            .unwrap(),
        UpdateOutcome::Applied
    );

    let found = repo
        .find_by_id("ws-u", &scope_ctx("user-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.name, "renamed");
    assert_eq!(found.description.as_deref(), Some("a description"));

    // An empty patch is a no-op (no columns to set), which is not a denial.
    assert_eq!(
        repo.update("ws-u", &WorkspacePatch::default(), &scope_ctx("user-1"))
            .await
            .unwrap(),
        UpdateOutcome::NoFields
    );

    // A caller outside the workspace's control scope matches no row, and says
    // so distinctly from the empty patch above — the two used to share `false`.
    assert_eq!(
        repo.update("ws-u", &patch, &scope_ctx("user-2"))
            .await
            .unwrap(),
        UpdateOutcome::NoMatch
    );
}

/// The run-config JSONB column `env_vars` lives on `workspaces`,
/// not `repositories`; this covers their patch + read-back round-trip at the
/// workspace layer.
#[sqlx::test]
async fn update_jsonb_run_config_round_trips(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-json", "user-1"))
        .await
        .unwrap();

    let env_vars = HashMap::from([("NODE_ENV".to_string(), "test".to_string())]);
    let patch = WorkspacePatch {
        env_vars: Some(Some(env_vars.clone())),
        ..Default::default()
    };
    assert_eq!(
        repo.update("ws-json", &patch, &scope_ctx("user-1"))
            .await
            .unwrap(),
        UpdateOutcome::Applied
    );

    let found = repo
        .find_by_id("ws-json", &scope_ctx("user-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.env_vars.unwrap(), env_vars);
}

// =========================================================================
// placements
// =========================================================================

#[sqlx::test]
async fn add_repo_rejects_duplicate_mount_name(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-m", "user-1"))
        .await
        .unwrap();

    let mut first = make_workspace_repo_row("wsr-1", "ws-m", "repo-1", true, 0);
    first.mount_name = Some("frontend".to_string());
    repo.add_repo(&first, &scope_ctx("user-1")).await.unwrap();

    // Same mount name in the same workspace violates the partial unique index.
    let mut dup = make_workspace_repo_row("wsr-2", "ws-m", "repo-2", false, 1);
    dup.mount_name = Some("frontend".to_string());
    assert!(repo.add_repo(&dup, &scope_ctx("user-1")).await.is_err());

    let mut ok = make_workspace_repo_row("wsr-3", "ws-m", "repo-3", false, 2);
    ok.mount_name = Some("backend".to_string());
    repo.add_repo(&ok, &scope_ctx("user-1")).await.unwrap();
}

#[sqlx::test]
async fn find_repos_for_workspaces_batches_by_id(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-1", "user-1"))
        .await
        .unwrap();
    repo.insert_workspace(&make_workspace_row("ws-2", "user-1"))
        .await
        .unwrap();

    repo.add_repo(
        &make_workspace_repo_row("wsr-1a", "ws-1", "repo-a", true, 0),
        &scope_ctx("user-1"),
    )
    .await
    .unwrap();
    repo.add_repo(
        &make_workspace_repo_row("wsr-1b", "ws-1", "repo-b", false, 1),
        &scope_ctx("user-1"),
    )
    .await
    .unwrap();
    repo.add_repo(
        &make_workspace_repo_row("wsr-2a", "ws-2", "repo-c", true, 0),
        &scope_ctx("user-1"),
    )
    .await
    .unwrap();

    let ids = vec!["ws-1".to_string(), "ws-2".to_string()];
    let placements = repo.find_repos_for_workspaces(&ids).await.unwrap();
    assert_eq!(placements.len(), 3);

    let ws1_count = placements
        .iter()
        .filter(|p| p.workspace_id == "ws-1")
        .count();
    let ws2_count = placements
        .iter()
        .filter(|p| p.workspace_id == "ws-2")
        .count();
    assert_eq!(ws1_count, 2);
    assert_eq!(ws2_count, 1);

    // An empty id list returns nothing (and doesn't error).
    assert!(
        repo.find_repos_for_workspaces(&[])
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test]
async fn readable_primary_repository_is_scoped_and_skips_deleted(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-1", "user-1"))
        .await
        .unwrap();
    repo.add_repo(
        &make_workspace_repo_row("wsr-1b", "ws-1", "repo-b", false, 0),
        &scope_ctx("user-1"),
    )
    .await
    .unwrap();
    repo.add_repo(
        &make_workspace_repo_row("wsr-1a", "ws-1", "repo-a", true, 1),
        &scope_ctx("user-1"),
    )
    .await
    .unwrap();

    let owner = repo
        .readable_primary_repository(&scope_ctx("user-1"), "ws-1")
        .await
        .unwrap();
    assert_eq!(owner.as_deref(), Some("repo-a"));

    let stranger = repo
        .readable_primary_repository(&scope_ctx("user-2"), "ws-1")
        .await
        .unwrap();
    assert_eq!(stranger, None);

    assert!(
        repo.soft_delete("ws-1", &scope_ctx("user-1"))
            .await
            .unwrap()
    );
    let deleted = repo
        .readable_primary_repository(&scope_ctx("user-1"), "ws-1")
        .await
        .unwrap();
    assert_eq!(deleted, None);
}

#[sqlx::test]
async fn readable_repositories_lists_every_placement_primary_first(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-1", "user-1"))
        .await
        .unwrap();
    for (id, repository, primary, position) in [
        ("wsr-1b", "repo-b", false, 0),
        ("wsr-1a", "repo-a", true, 1),
    ] {
        repo.add_repo(
            &make_workspace_repo_row(id, "ws-1", repository, primary, position),
            &scope_ctx("user-1"),
        )
        .await
        .unwrap();
    }

    let owner = repo
        .readable_repositories(&scope_ctx("user-1"), "ws-1")
        .await
        .unwrap();
    assert_eq!(owner, ["repo-a", "repo-b"]);

    let stranger = repo
        .readable_repositories(&scope_ctx("user-2"), "ws-1")
        .await
        .unwrap();
    assert!(stranger.is_empty());
}

/// The rows `checkout_mount_names` names in checkout order, without a
/// deleted repository, which a sandbox does not clone.
#[sqlx::test]
async fn checkout_placements_come_primary_first_with_their_repository(pool: PgPool) {
    let repositories = PgRepositoryDao(pool.clone());
    for id in ["repo-a", "repo-b", "repo-gone"] {
        repositories
            .insert(&make_repository_row(id, "user-1"))
            .await
            .unwrap();
    }
    assert!(
        repositories
            .soft_delete("repo-gone", &scope_ctx("user-1"))
            .await
            .unwrap()
    );
    let dao = PgWorkspaceDao(pool.clone());
    dao.insert_workspace(&make_workspace_row("ws-1", "user-1"))
        .await
        .unwrap();
    for (id, repository, primary, position) in [
        ("wsr-a", "repo-a", false, 0),
        ("wsr-gone", "repo-gone", false, 1),
        ("wsr-b", "repo-b", true, 2),
    ] {
        dao.add_repo(
            &make_workspace_repo_row(id, "ws-1", repository, primary, position),
            &scope_ctx("user-1"),
        )
        .await
        .unwrap();
    }

    let rows = dao
        .find_checkout_placements(&["ws-1".to_string()])
        .await
        .unwrap();

    let placed: Vec<(&str, &str, bool)> = rows
        .iter()
        .map(|row| {
            (
                row.repository_id.as_str(),
                row.remote_url.as_str(),
                row.is_primary,
            )
        })
        .collect();
    assert_eq!(
        placed,
        [
            ("repo-b", "https://github.com/test/repo-b.git", true),
            ("repo-a", "https://github.com/test/repo-a.git", false),
        ]
    );
}

/// The Script read a Task's scope authorizes: any viewer's, empty for a
/// Workspace that declared none, and absent once the Workspace is deleted.
#[sqlx::test]
async fn scripts_unscoped_reads_any_live_workspace(pool: PgPool) {
    let repo = PgWorkspaceDao(pool.clone());
    repo.insert_workspace(&make_workspace_row("ws-s", "user-1"))
        .await
        .unwrap();

    assert_eq!(
        repo.scripts_unscoped("ws-s").await.unwrap(),
        Some(Vec::new())
    );

    assert!(
        repo.soft_delete("ws-s", &scope_ctx("user-1"))
            .await
            .unwrap()
    );
    assert_eq!(repo.scripts_unscoped("ws-s").await.unwrap(), None);
    assert_eq!(repo.scripts_unscoped("ws-missing").await.unwrap(), None);
}
