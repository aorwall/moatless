//! The Workspace reads, and the few statements that still touch tables
//! holding a Workspace id.

use async_trait::async_trait;

use super::models::{
    CheckoutPlacementRow, ListedWorkspace, ScriptConfig, Workspace, WorkspaceRepo,
};
use moatless_core::db::DbPool;

use moatless_types::access_control::ScopeContext;
use moatless_workspace_types::config::DeclaredPlugins;

/// The reads every Workspace consumer makes, answered by
/// [`super::catalog::WorkspaceCatalog`].
// reason: `credentials::service` gates its writes on the owning workspace row,
// so its unit tests need a workspace read they can steer.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub(crate) trait WorkspaceDao: Send + Sync {
    /// A live Workspace's Scripts, unscoped: `None` when it is gone or
    /// deleted. A stored value that will not decode reads as no Scripts.
    ///
    /// The caller must already have authorized the read through a Task that
    /// runs in this Workspace; nothing here checks the viewer.
    async fn scripts_unscoped(
        &self,
        workspace_id: &str,
    ) -> Result<Option<Vec<ScriptConfig>>, sqlx::Error>;

    /// The Workspace's declared `plugins`, unscoped: `None` when it declares
    /// none or is gone. See [`moatless_workspace_types::config::WorkspaceConfig::plugins`].
    fn declared_plugins(&self, workspace_id: &str) -> Option<DeclaredPlugins>;

    /// Fetch a declared workspace by id or a previous id, filtered by the
    /// caller's ACL scope. Returns `None` when none is declared or it is
    /// outside the scope.
    async fn find_by_id(
        &self,
        id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Workspace>, sqlx::Error>;

    /// List the declared workspaces visible to the caller, ordered by name.
    async fn list(&self, ctx: &ScopeContext) -> Result<Vec<Workspace>, sqlx::Error>;

    /// Resolve `(id, name)` for several workspaces in one query, to label rows
    /// that already reference a workspace by id — deliberately not
    /// scope-filtered since the caller was already authorized for the owning
    /// row; missing or soft-deleted ids are simply absent.
    async fn find_names_by_ids(&self, ids: &[String])
    -> Result<Vec<(String, String)>, sqlx::Error>;

    /// Every workspace the caller may read, plus every id in `also_include`
    /// regardless of readability; an undeclared one as a `deleted` stand-in.
    ///
    /// Each row says which half admitted it ([`ListedWorkspace`]): projecting
    /// both the same way would leak the widened half's config.
    async fn list_readable_including(
        &self,
        ctx: &ScopeContext,
        also_include: &[String],
    ) -> Result<Vec<ListedWorkspace>, sqlx::Error>;

    /// Every live workspace placing this repository, primary placements first
    /// then oldest first.
    ///
    /// Not scope-filtered: this answers "where can work on this repository
    /// run".
    async fn find_by_repository(&self, repository_id: &str) -> Result<Vec<Workspace>, sqlx::Error>;

    /// List a workspace's repo placements, primary first then by `position`.
    async fn find_repos(&self, workspace_id: &str) -> Result<Vec<WorkspaceRepo>, sqlx::Error>;

    /// List repo placements for several workspaces in one query (avoids the N+1
    /// in list endpoints). Ordered by workspace, then primary/position.
    async fn find_repos_for_workspaces(
        &self,
        workspace_ids: &[String],
    ) -> Result<Vec<WorkspaceRepo>, sqlx::Error>;

    /// The placements of these workspaces a sandbox can clone, each with its
    /// repository's name and remote, ordered by workspace, primary first, then
    /// `position`. Unscoped: callers pass only ids the viewer may read.
    ///
    /// A placement whose repository is gone or has no remote is left out, as
    /// provisioning leaves it out of the checkouts.
    async fn find_checkout_placements(
        &self,
        workspace_ids: &[String],
    ) -> Result<Vec<CheckoutPlacementRow>, sqlx::Error>;

    /// The workspace's primary repo placement (the diff/PR/AGENTS.md target),
    /// falling back to the lowest-`position` repo when none is flagged primary.
    async fn find_primary_repo(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRepo>, sqlx::Error>;

    /// The repository id of [`Self::find_primary_repo`]'s placement, read only
    /// when the caller may read the live Workspace.
    ///
    /// `None` when the Workspace is unreadable, deleted, missing or places no
    /// repository: one statement, so the scope check and the pick cannot drift.
    async fn readable_primary_repository(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Option<String>, sqlx::Error>;

    /// The repository id of every placement, ordered as [`Self::find_repos`],
    /// read only when the caller may read the live Workspace; empty when
    /// [`Self::readable_primary_repository`] would be `None`.
    async fn readable_repositories(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<String>, sqlx::Error>;
}

/// The tables holding a Workspace id, and the column holding it. A
/// `scope_kind` table holds one only where `scope_kind = 'workspace'`.
///
/// No `workspace_listing_changes`: its rows record a change to the id they
/// name. A start records one for every renamed id, so moving them would make
/// each start move the rows the start before it recorded.
const WORKSPACE_ID_COLUMNS: &[(&str, &str, &[&str])] = &[
    ("tasks", "workspace_id", &[]),
    ("sandboxes", "workspace_id", &[]),
    ("loop_configs", "workspace_id", &[]),
    (
        "plugin_activations",
        "workspace_id",
        &["plugin_id", "skill_name", "user_id"],
    ),
    ("workspace_credentials", "workspace_id", &["provider"]),
    ("memory_entries", "scope_id", &["scope_kind", "key"]),
    ("record_collections", "scope_id", &["scope_kind", "name"]),
];

/// Point every reference to an id in `renamed` (`(old, new)` pairs) at its new
/// id, in one transaction. Idempotent: a second run finds nothing to move.
///
/// A row whose move would collide with a row the new id already holds, under
/// the table's unique key, stays on the old id, and is logged per table.
pub(crate) async fn rewrite_workspace_ids(
    db: &DbPool,
    renamed: &[(String, String)],
) -> Result<u64, sqlx::Error> {
    if renamed.is_empty() {
        return Ok(0);
    }
    let (old, new): (Vec<String>, Vec<String>) = renamed.iter().cloned().unzip();
    let mut tx = db.begin().await?;
    let mut moved = 0;
    for (table, column, unique) in WORKSPACE_ID_COLUMNS {
        let scoped = if *column == "scope_id" {
            "AND t.scope_kind = 'workspace'"
        } else {
            ""
        };
        let clash = unique
            .iter()
            .map(|c| format!("AND o.{c} IS NOT DISTINCT FROM t.{c} "))
            .collect::<Vec<_>>()
            .concat();
        let guard = if unique.is_empty() {
            String::new()
        } else {
            format!("AND NOT EXISTS (SELECT 1 FROM {table} o WHERE o.{column} = m.new_id {clash})")
        };
        let sql = format!(
            "UPDATE {table} t SET {column} = m.new_id \
             FROM unnest($1::text[], $2::text[]) AS m(old_id, new_id) \
             WHERE t.{column} = m.old_id {scoped} {guard}"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&old)
            .bind(&new)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if rows > 0 {
            tracing::info!(
                table,
                moved = rows,
                "Moved references to renamed workspace ids"
            );
        }
        moved += rows;
        let left: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table} t WHERE t.{column} = ANY($1) {scoped}"
        )))
        .bind(&old)
        .fetch_one(&mut *tx)
        .await?;
        if left > 0 {
            tracing::warn!(table, left, "References left on renamed workspace ids");
        }
    }
    tx.commit().await?;
    Ok(moved)
}

/// Take the session advisory lock serializing loop workspace provisioning for one
/// repository URL, on a connection detached from the pool.
///
/// Detached deliberately: dropped on a panic it closes, which releases the
/// lock, where a pooled one would return to the pool still holding it.
pub(crate) async fn lock_workspace_provision(
    db: &DbPool,
    url_key: &str,
) -> Result<sqlx::PgConnection, sqlx::Error> {
    let mut lock = db.acquire().await?.detach();
    sqlx::query("SELECT pg_advisory_lock(hashtext($1))")
        .bind(format!("workspace-provision:{url_key}"))
        .execute(&mut lock)
        .await?;
    Ok(lock)
}

/// Release [`lock_workspace_provision`]'s lock and close its connection.
pub(crate) async fn unlock_workspace_provision(
    mut lock: sqlx::PgConnection,
    url_key: &str,
) -> Result<(), sqlx::Error> {
    let unlocked = sqlx::query("SELECT pg_advisory_unlock(hashtext($1))")
        .bind(format!("workspace-provision:{url_key}"))
        .execute(&mut lock)
        .await;
    let _ = sqlx::Connection::close(lock).await;
    unlocked.map(drop)
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_db_tests.rs"]
mod db_tests;
