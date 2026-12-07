//! Workspaces capabilities, built over the shared pool.
//!
//! A host passes the pool and takes a capability handle. The stores behind each
//! handle stay private to this crate.

use std::sync::Arc;

use moatless_core::config::WorkspaceSyncConfig;
use moatless_core::db::DbPool;
use moatless_core::declared_workspaces::DeclaredWorkspaces;
use moatless_identity::secret::audit::SecretAudit;
use moatless_identity::secret::service::SecretCipher;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_source_control::SourceControlDrivers;
use moatless_workspace_ports::RepositoryReader;

use crate::plugin::archive::PluginArchives;
use crate::plugin::dao::PgPluginDao;
use crate::plugin::declared::DeclaredActivations;
use crate::plugin::operations::Plugins;
use crate::plugin::sync::PluginSyncService;
use crate::ports::{RepositoryProjection, WorkspaceProjection};
use crate::repository::branches::RepositoryBranchService;
use crate::repository::dao::PgRepositoryDao;
use crate::repository::operations::Repositories;
use crate::repository::org_sync::OrgSync;
use crate::skill::fetcher::SkillFetcher;
use crate::skill::service::SkillService;
use crate::workspace::catalog::{AccountLookup, WorkspaceCatalog};
use crate::workspace::credentials::dao::PgWorkspaceCredentialDao;
use crate::workspace::credentials::service::WorkspaceCredentialService;
use crate::workspace::git_sync::GitSyncService;
use crate::workspace::operations::Workspaces;

/// The `repositories` table, as a host and the repository routes reach it.
pub fn repositories(db: DbPool) -> Arc<Repositories> {
    Arc::new(Repositories::new(Arc::new(PgRepositoryDao(db))))
}

/// The catalog of every Workspace `declared` makes over the registered
/// repositories, built empty: call [`WorkspaceCatalog::rebuild`] before
/// serving.
#[cfg(not(any(test, feature = "test-support")))]
pub fn workspace_catalog(
    db: DbPool,
    declared: DeclaredWorkspaces,
    activations: DeclaredActivations,
    accounts: Arc<dyn AccountLookup>,
) -> Arc<WorkspaceCatalog> {
    Arc::new(WorkspaceCatalog::new(
        declared,
        activations,
        Arc::new(PgRepositoryDao(db.clone())),
        accounts,
        Some(db),
    ))
}

/// The catalog a test's database holds, so every handle a test builds over
/// one pool sees what any of them seeded.
#[cfg(any(test, feature = "test-support"))]
pub fn workspace_catalog(
    db: DbPool,
    declared: DeclaredWorkspaces,
    activations: DeclaredActivations,
    accounts: Arc<dyn AccountLookup>,
) -> Arc<WorkspaceCatalog> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    static CATALOGS: LazyLock<Mutex<HashMap<String, Arc<WorkspaceCatalog>>>> =
        LazyLock::new(Mutex::default);
    let key = db
        .connect_options()
        .get_database()
        .unwrap_or_default()
        .to_string();
    let mut catalogs = CATALOGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A finished test's pool is closed but still holds `#[sqlx::test]`'s
    // shared connection permits until dropped; keeping it starves later tests
    // into `PoolTimedOut`.
    catalogs.retain(|_, catalog| !catalog.pool_closed());
    catalogs
        .entry(key)
        .or_insert_with(|| {
            Arc::new(WorkspaceCatalog::new(
                declared,
                activations,
                Arc::new(PgRepositoryDao(db.clone())),
                accounts,
                Some(db),
            ))
        })
        .clone()
}

/// The workspace capability over `catalog`.
pub fn catalog_workspaces(catalog: Arc<WorkspaceCatalog>) -> Arc<Workspaces> {
    Arc::new(Workspaces::new(catalog))
}

/// The workspace capability over the catalog `db`'s test seeds.
#[cfg(any(test, feature = "test-support"))]
pub fn workspaces(db: DbPool) -> Arc<Workspaces> {
    catalog_workspaces(test_catalog(db))
}

/// The catalog `db`'s test seeds, with no Helm entries.
#[cfg(any(test, feature = "test-support"))]
pub fn test_catalog(db: DbPool) -> Arc<WorkspaceCatalog> {
    workspace_catalog(
        db,
        DeclaredWorkspaces::default(),
        DeclaredActivations::default(),
        Arc::new(NoAccounts),
    )
}

/// Resolves no account, for a catalog whose entries name none.
#[cfg(any(test, feature = "test-support"))]
pub struct NoAccounts;

#[cfg(any(test, feature = "test-support"))]
#[async_trait::async_trait]
impl AccountLookup for NoAccounts {
    async fn account_id(
        &self,
        _key: &str,
    ) -> Result<Option<String>, moatless_types::store::StoreError> {
        Ok(None)
    }
}

/// The plugin and skill tables, with `catalog`'s declared activation records,
/// as a host and the plugin routes reach them.
pub fn plugins(db: DbPool, catalog: Arc<WorkspaceCatalog>) -> Arc<Plugins> {
    Arc::new(Plugins::new(Arc::new(PgPluginDao(db)), catalog))
}

/// The catalog, placement and plugin stores behind the `WorkspaceResolver`
/// port, delivering the plugin skills last stored without syncing them.
pub fn workspace_resolver(db: DbPool, catalog: Arc<WorkspaceCatalog>) -> Arc<WorkspaceProjection> {
    Arc::new(WorkspaceProjection::new(
        catalog.clone(),
        Arc::new(PgRepositoryDao(db.clone())),
        plugins(db, catalog),
        None,
    ))
}

/// [`workspace_resolver`], syncing each live plugin through `plugin_sync`
/// before it resolves a sandbox's plugin deliveries.
pub fn syncing_workspace_resolver(
    db: DbPool,
    catalog: Arc<WorkspaceCatalog>,
    plugin_sync: Arc<PluginSyncService>,
) -> Arc<WorkspaceProjection> {
    Arc::new(WorkspaceProjection::new(
        catalog.clone(),
        Arc::new(PgRepositoryDao(db.clone())),
        plugins(db, catalog),
        Some(plugin_sync),
    ))
}

/// The `repositories` store narrowed to what a peer band reads.
pub fn repository_reader(db: DbPool) -> Arc<dyn RepositoryReader> {
    Arc::new(RepositoryProjection::new(Arc::new(PgRepositoryDao(db))))
}

/// Warns about retired `.moatless/` files and rebuilds `catalog` on a
/// repository's sync, reading files through `drivers`.
pub fn git_sync(
    catalog: Arc<WorkspaceCatalog>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    drivers: Arc<SourceControlDrivers>,
) -> Arc<GitSyncService> {
    Arc::new(GitSyncService::new(catalog, git_host_tokens, drivers))
}

/// Mirrors the GitHub organizations `config` names into the registry; `None`
/// when it names none.
pub fn org_sync(
    repositories: Arc<Repositories>,
    git_sync: Arc<GitSyncService>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    drivers: Arc<SourceControlDrivers>,
    config: &WorkspaceSyncConfig,
) -> Option<OrgSync> {
    OrgSync::new(repositories, git_sync, git_host_tokens, drivers, config)
}

/// Lists the branches of a repository the caller may read.
pub fn repository_branches(
    db: DbPool,
    catalog: Arc<WorkspaceCatalog>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    drivers: Arc<SourceControlDrivers>,
) -> Arc<RepositoryBranchService> {
    Arc::new(RepositoryBranchService::new(
        Arc::new(PgRepositoryDao(db)),
        catalog,
        git_host_tokens,
        drivers,
    ))
}

/// Provider credentials pinned to a Workspace.
///
/// `cipher` is `None` without an encryption key, forcing every path to 503
/// instead of an unencrypted write.
pub fn workspace_credentials(
    db: DbPool,
    catalog: Arc<WorkspaceCatalog>,
    audits: Arc<SecretAudit>,
    cipher: Option<Arc<dyn SecretCipher>>,
) -> Arc<WorkspaceCredentialService> {
    Arc::new(WorkspaceCredentialService::new(
        Arc::new(PgWorkspaceCredentialDao(db)),
        catalog,
        audits,
        cipher,
    ))
}

/// Syncs plugin content into stored skills, and reads them back.
pub fn plugin_sync(
    db: DbPool,
    fetcher: Arc<dyn SkillFetcher>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
) -> Arc<PluginSyncService> {
    Arc::new(PluginSyncService::new(
        Arc::new(PgPluginDao(db)),
        fetcher,
        git_host_tokens,
    ))
}

/// Plugin archives served to sandboxes, cached by commit.
pub fn plugin_archives(
    fetcher: Arc<dyn SkillFetcher>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
) -> Arc<PluginArchives> {
    Arc::new(PluginArchives::new(fetcher, git_host_tokens))
}

/// Skill discovery across a workspace and the plugins its activations name.
pub fn skills(
    db: DbPool,
    catalog: Arc<WorkspaceCatalog>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    fetcher: Arc<dyn SkillFetcher>,
    plugin_sync: Arc<PluginSyncService>,
    ttl: std::time::Duration,
) -> Arc<SkillService> {
    Arc::new(SkillService::new(
        Arc::new(PgRepositoryDao(db.clone())),
        catalog.clone(),
        plugins(db, catalog),
        git_host_tokens,
        fetcher,
        plugin_sync,
        ttl,
    ))
}

/// Write one repository row, for a consumer's PostgreSQL tests.
#[cfg(any(test, feature = "test-support"))]
pub async fn seed_repository(
    db: &DbPool,
    row: &crate::repository::models::Repository,
) -> Result<(), sqlx::Error> {
    use crate::repository::dao::RepositoryDao;

    PgRepositoryDao(db.clone()).insert(row).await
}

/// Read one repository row under a caller's scope, for a consumer's PostgreSQL
/// tests.
#[cfg(any(test, feature = "test-support"))]
pub async fn find_repository(
    db: &DbPool,
    id: &str,
    ctx: &moatless_types::access_control::ScopeContext,
) -> Result<Option<crate::repository::models::Repository>, sqlx::Error> {
    use crate::repository::dao::RepositoryDao;

    PgRepositoryDao(db.clone()).find_by_id(id, ctx).await
}
