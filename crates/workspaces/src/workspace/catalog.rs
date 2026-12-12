//! Every Workspace there is, held in memory: the deployment's Helm entries and
//! one default per registered repository, built from `workspaceDefaults`.
//!
//! Nothing is stored. A rebuild reads the repositories and the users the
//! entries name, and replaces the whole snapshot at once.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use moatless_core::db::DbPool;
use moatless_core::declared_workspaces::DeclaredWorkspaces;
use moatless_types::access_control::{Scope, ScopeContext, ScopedResource};
use moatless_types::store::StoreError;
use moatless_types::user::UserRef;
use moatless_types::workspace::WorkspaceId;
use moatless_workspace_types::config::WorkspaceConfig;
use tracing::{info, warn};

use super::dao::WorkspaceDao;
use super::models::{
    CheckoutPlacementRow, ListedWorkspace, ScriptConfig, Workspace, WorkspaceKind, WorkspaceRepo,
    WorkspaceSource,
};
use crate::plugin::activation::WorkspaceSkillSet;
use crate::plugin::declared::DeclaredUserSkills;
use crate::repository::dao::RepositoryDao;
use crate::repository::models::Repository;
use crate::repository::remote::normalize_remote_url;
use moatless_types::plugin::{DefaultSkills, UserSkills};

/// The `source_key` a derived default Workspace reports.
const DEFAULT_KEY: &str = "default";

/// One Workspace in the catalog.
#[derive(Debug, Clone)]
pub struct CatalogWorkspace {
    pub workspace: Workspace,
    /// Primary first, then in declared order.
    pub repos: Vec<WorkspaceRepo>,
    /// The entry it was built from; a derived default's has only run config.
    pub config: Arc<WorkspaceConfig>,
}

/// An entry left out of the catalog until a rebuild can resolve it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub key: String,
    pub reason: String,
}

#[derive(Default)]
struct Snapshot {
    /// Derived defaults by repository age, then entries in declared order:
    /// [`WorkspaceDao::find_by_repository`]'s tie-break.
    workspaces: Vec<Arc<CatalogWorkspace>>,
    by_id: HashMap<String, usize>,
    /// Each `replacesDefault` entry's replaced `ws_repo_` id to the entry's id.
    renamed: HashMap<String, String>,
    skipped: Vec<Skipped>,
    /// Each declaring person's skill changes, by their account id.
    personal_skills: HashMap<uuid::Uuid, Arc<UserSkills>>,
}

impl Snapshot {
    fn get(&self, id: &str) -> Option<&Arc<CatalogWorkspace>> {
        let id = self.renamed.get(id).map_or(id, String::as_str);
        self.by_id.get(id).map(|&i| &self.workspaces[i])
    }

    /// Add `workspace`, replacing one with its id.
    fn insert(&mut self, workspace: CatalogWorkspace) {
        let id = workspace.workspace.id.clone();
        if let Some(&i) = self.by_id.get(&id) {
            self.workspaces[i] = Arc::new(workspace);
        } else {
            self.by_id.insert(id, self.workspaces.len());
            self.workspaces.push(Arc::new(workspace));
        }
    }

    fn readable(&self, ctx: &ScopeContext, id: &str) -> Option<&Arc<CatalogWorkspace>> {
        self.get(id).filter(|w| can_read(ctx, &w.workspace))
    }
}

fn can_read(ctx: &ScopeContext, workspace: &Workspace) -> bool {
    ctx.can_read(&ScopedResource::borrowed(
        workspace.scope,
        workspace.owner_user_id.as_deref(),
    ))
}

/// Where an entry's `owner` and `runAs` find their accounts.
#[async_trait]
pub trait AccountLookup: Send + Sync {
    /// The id of the account signing in under `key` (`provider|subject`).
    async fn account_id(&self, key: &str) -> Result<Option<String>, StoreError>;
}

#[async_trait]
impl AccountLookup for moatless_identity::ports::UserDirectory {
    async fn account_id(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .user_id_by_sign_in_key(key)
            .await?
            .map(|id| id.to_string()))
    }
}

/// The catalog, rebuilt at startup, on a repository's register or removal,
/// and on every workspace sync tick so each replica converges.
pub struct WorkspaceCatalog {
    declared: DeclaredWorkspaces,
    user_skills: DeclaredUserSkills,
    default_skills: Arc<DefaultSkills>,
    repositories: Arc<dyn RepositoryDao>,
    users: Arc<dyn AccountLookup>,
    /// Where a changed project row is recorded for T3; `None` records none.
    db: Option<DbPool>,
    snapshot: RwLock<Arc<Snapshot>>,
    /// Serializes rebuilds, so an older read never replaces a newer one.
    rebuilding: tokio::sync::Mutex<()>,
    /// Workspaces a test seeded, kept across rebuilds.
    #[cfg(any(test, feature = "test-support"))]
    seeded: std::sync::Mutex<Vec<CatalogWorkspace>>,
}

impl WorkspaceCatalog {
    pub(crate) fn new(
        declared: DeclaredWorkspaces,
        user_skills: DeclaredUserSkills,
        repositories: Arc<dyn RepositoryDao>,
        users: Arc<dyn AccountLookup>,
        db: Option<DbPool>,
    ) -> Self {
        Self {
            default_skills: Arc::new(declared.defaults.skills.clone().unwrap_or_default()),
            declared,
            user_skills,
            repositories,
            users,
            db,
            snapshot: RwLock::new(Arc::new(Snapshot::default())),
            rebuilding: tokio::sync::Mutex::new(()),
            #[cfg(any(test, feature = "test-support"))]
            seeded: std::sync::Mutex::default(),
        }
    }

    fn current(&self) -> Arc<Snapshot> {
        // reason: a poisoned lock only means a writer panicked between two
        // whole snapshots; the one it holds is still whole.
        self.snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The Workspace `id` names, or the entry that replaces `id`'s default
    /// Workspace under [`WorkspaceConfig::replaces_default`].
    pub fn get(&self, id: &str) -> Option<Arc<CatalogWorkspace>> {
        self.current().get(id).cloned()
    }

    /// Every renamed id and the id it is now, for
    /// [`super::dao::rewrite_workspace_ids`].
    pub fn renamed(&self) -> Vec<(String, String)> {
        let mut renamed: Vec<_> = self
            .current()
            .renamed
            .iter()
            .map(|(old, new)| (old.clone(), new.clone()))
            .collect();
        renamed.sort();
        renamed
    }

    /// Point every stored reference to a renamed id at the id it is now. See
    /// [`super::dao::rewrite_workspace_ids`].
    pub async fn rewrite_renamed_ids(&self, db: &DbPool) -> Result<u64, sqlx::Error> {
        super::dao::rewrite_workspace_ids(db, &self.renamed()).await
    }

    /// Record a listing change for every Workspace and every renamed id, so a
    /// resuming T3 client refetches each project row. Deliberately all of them
    /// rather than [`Self::rebuild_after_change`]'s diff: a Helm rename arrives
    /// only through a start, which has no previous catalog to diff against.
    pub async fn record_every_project(&self, db: &DbPool) {
        let snapshot = self.current();
        let mut ids: Vec<String> = snapshot
            .workspaces
            .iter()
            .map(|w| w.workspace.id.clone())
            .collect();
        ids.extend(snapshot.renamed.keys().cloned());
        record_changes(db, &ids).await;
    }

    /// The skill set of `workspace_id`; with none, or one nobody declared,
    /// the defaults alone.
    pub fn skill_set(&self, workspace_id: Option<&str>) -> WorkspaceSkillSet {
        WorkspaceSkillSet {
            defaults: self.default_skills.clone(),
            entry: workspace_id
                .and_then(|id| self.get(id))
                .and_then(|w| w.config.skills.clone()),
        }
    }

    /// `user`'s own skill changes, from their `auth.users` entry as of the
    /// last rebuild.
    pub fn personal_skills(&self, user: uuid::Uuid) -> Option<Arc<UserSkills>> {
        self.current().personal_skills.get(&user).cloned()
    }

    /// The entries the last rebuild could not resolve.
    pub fn skipped(&self) -> Vec<Skipped> {
        self.current().skipped.clone()
    }

    /// Rebuild, logging each entry left out. A failed read keeps the previous
    /// snapshot.
    pub async fn rebuild(&self) {
        if let Err(e) = self.try_rebuild(false).await {
            warn!(error = %e, "Failed to rebuild the workspace catalog; keeping the previous one");
        }
    }

    /// [`Self::rebuild`] after a change this replica made, recording each
    /// changed project row so connected T3 clients learn of it.
    pub async fn rebuild_after_change(&self) {
        if let Err(e) = self.try_rebuild(true).await {
            warn!(error = %e, "Failed to rebuild the workspace catalog; keeping the previous one");
        }
    }

    pub(crate) async fn try_rebuild(&self, record: bool) -> Result<(), StoreError> {
        let _rebuilding = self.rebuilding.lock().await;
        #[expect(
            clippy::disallowed_methods,
            reason = "the catalog holds every user's Workspaces"
        )]
        let sys = ScopeContext::system();
        let repositories = self
            .repositories
            .list_all(&sys)
            .await
            .map_err(|e| StoreError::with_source("list the repositories", e))?;
        let mut users = HashMap::new();
        for entry in &self.declared.entries {
            for user in [&entry.owner, &entry.run_as].into_iter().flatten() {
                let key = user.sign_in_key();
                if let std::collections::hash_map::Entry::Vacant(vacant) = users.entry(key) {
                    let id = self.users.account_id(vacant.key()).await?;
                    vacant.insert(id);
                }
            }
        }
        let mut next = build(&self.declared, &repositories, &users);
        next.personal_skills = self.personal_skills_by_account().await?;
        #[cfg(any(test, feature = "test-support"))]
        for seeded in self.seeded_workspaces() {
            next.insert(seeded);
        }
        for skip in &next.skipped {
            warn!(key = %skip.key, reason = %skip.reason, "Helm-declared workspace left out until the next rebuild");
        }
        let previous = {
            let mut snapshot = self
                .snapshot
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *snapshot, Arc::new(next))
        };
        let changed = changed_ids(&previous, &self.current());
        if record && let Some(db) = &self.db {
            record_changes(db, &changed).await;
        }
        if !changed.is_empty() {
            info!(changed = changed.len(), "Rebuilt the workspace catalog");
        }
        Ok(())
    }
}

impl WorkspaceCatalog {
    /// Each declaring person's skill changes by account id; one with no
    /// account yet is left out until a rebuild after their first sign-in.
    async fn personal_skills_by_account(
        &self,
    ) -> Result<HashMap<uuid::Uuid, Arc<UserSkills>>, StoreError> {
        let mut out = HashMap::new();
        for (key, records) in self.user_skills.personal() {
            let Some(account) = self.users.account_id(key).await? else {
                continue;
            };
            match uuid::Uuid::parse_str(&account) {
                Ok(id) => {
                    out.insert(id, Arc::new(records.clone()));
                }
                Err(e) => {
                    warn!(%account, error = %e, "Account id is not a UUID; its declared skills are ignored");
                }
            }
        }
        Ok(out)
    }
}

/// The ids whose project row differs between `before` and `after`.
fn changed_ids(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    let projected = |w: &CatalogWorkspace| {
        let w = &w.workspace;
        format!(
            "{:?}{:?}{:?}{:?}{:?}{:?}{:?}",
            w.name, w.icon, w.scope, w.owner_user_id, w.default_model, w.default_effort, w.scripts
        )
    };
    let mut changed: Vec<String> = after
        .workspaces
        .iter()
        .filter(|w| {
            before
                .by_id
                .get(&w.workspace.id)
                .is_none_or(|&i| projected(&before.workspaces[i]) != projected(w))
        })
        .map(|w| w.workspace.id.clone())
        .collect();
    changed.extend(
        before
            .workspaces
            .iter()
            .filter(|w| !after.by_id.contains_key(&w.workspace.id))
            .map(|w| w.workspace.id.clone()),
    );
    changed
}

async fn record_changes(db: &DbPool, ids: &[String]) {
    for id in ids {
        let recorded = async {
            let mut tx = db.begin().await?;
            moatless_core::change_feed::listing::record_workspace_change(&mut tx, id).await?;
            tx.commit().await
        };
        if let Err(e) = recorded.await {
            warn!(workspace_id = %id, error = %e, "Failed to record a workspace listing change");
        }
    }
}

/// The snapshot `declared` makes over `repositories`, with `users` mapping
/// each sign-in key an entry names to its account, if it has one.
fn build(
    declared: &DeclaredWorkspaces,
    repositories: &[Repository],
    users: &HashMap<String, Option<String>>,
) -> Snapshot {
    let mut by_url: HashMap<String, Vec<&Repository>> = HashMap::new();
    for r in repositories.iter().filter(|r| !r.deleted) {
        if let Some(remote) = &r.remote {
            by_url
                .entry(normalize_remote_url(&remote.url))
                .or_default()
                .push(r);
        }
    }
    let mut snapshot = Snapshot::default();
    let mut entries = Vec::new();
    let mut replaced = std::collections::HashSet::new();
    for entry in &declared.entries {
        match resolve_entry(entry, &by_url, users) {
            Ok(workspace) => {
                let id = workspace.workspace.id.clone();
                if entry.replaces_default
                    && let Some(repo) = workspace.repos.first()
                {
                    replaced.insert(repo.repository_id.clone());
                    snapshot.renamed.insert(
                        WorkspaceId::default_for(&repo.repository_id).into_string(),
                        id,
                    );
                }
                entries.push(workspace);
            }
            Err(reason) => snapshot.skipped.push(Skipped {
                key: entry.key.clone(),
                reason,
            }),
        }
    }
    let mut repositories: Vec<&Repository> = repositories
        .iter()
        .filter(|r| r.remote.is_some() && !r.deleted && !replaced.contains(&r.id))
        .collect();
    repositories.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    let defaults = repositories
        .into_iter()
        .map(|r| default_workspace(declared, r));
    for workspace in defaults.chain(entries) {
        snapshot.insert(workspace);
    }
    snapshot
}

fn default_workspace(declared: &DeclaredWorkspaces, repository: &Repository) -> CatalogWorkspace {
    let id = WorkspaceId::default_for(&repository.id).into_string();
    let config = declared
        .defaults
        .entry(DEFAULT_KEY.to_string(), repository.name.clone());
    let repos = vec![placement(&id, &repository.id, None, None, true, 0)];
    let mut workspace = workspace_from(&id, &config, &repos);
    workspace.source_repository_id = Some(repository.id.clone());
    workspace.scope = repository.scope;
    workspace.owner_user_id = repository.owner_user_id.clone();
    CatalogWorkspace {
        workspace,
        repos,
        config: Arc::new(config),
    }
}

/// `entry` over the registered repositories `by_url`. A URL resolves to the
/// global repository, else to the entry owner's own.
fn resolve_entry(
    entry: &WorkspaceConfig,
    by_url: &HashMap<String, Vec<&Repository>>,
    users: &HashMap<String, Option<String>>,
) -> Result<CatalogWorkspace, String> {
    let id = WorkspaceId::declared(&entry.key).into_string();
    let user = |field: &str, user: &Option<UserRef>| -> Result<Option<String>, String> {
        let Some(user) = user else {
            return Ok(None);
        };
        let key = user.sign_in_key();
        users
            .get(&key)
            .cloned()
            .flatten()
            .map(Some)
            .ok_or_else(|| format!("{field} `{key}` has no account yet"))
    };
    let owner = user("owner", &entry.owner)?;
    let run_as = user("runAs", &entry.run_as)?;
    let primary = entry.repos.iter().position(|r| r.primary).unwrap_or(0);
    let mut repos = Vec::with_capacity(entry.repos.len());
    for (position, r) in entry.repos.iter().enumerate() {
        let candidates = by_url
            .get(&normalize_remote_url(&r.url))
            .map_or(&[][..], Vec::as_slice);
        let repository = candidates
            .iter()
            .find(|c| c.scope == Scope::Global)
            .or_else(|| {
                candidates
                    .iter()
                    .find(|c| c.scope == Scope::User && owner.is_some() && c.owner_user_id == owner)
            })
            .ok_or_else(|| format!("`{}` is not a registered repository", r.url))?;
        repos.push(placement(
            &id,
            &repository.id,
            r.branch.clone(),
            r.mount_name.clone(),
            position == primary,
            i32::try_from(position).unwrap_or(i32::MAX),
        ));
    }
    repos.sort_by_key(|r| (!r.is_primary, r.position));
    let mut workspace = workspace_from(&id, entry, &repos);
    workspace.scope = if owner.is_some() {
        Scope::User
    } else {
        Scope::Global
    };
    workspace.owner_user_id = owner;
    workspace.run_as_user_id = run_as;
    Ok(CatalogWorkspace {
        workspace,
        repos,
        config: Arc::new(entry.clone()),
    })
}

fn placement(
    workspace_id: &str,
    repository_id: &str,
    branch: Option<String>,
    mount_name: Option<String>,
    is_primary: bool,
    position: i32,
) -> WorkspaceRepo {
    WorkspaceRepo {
        id: format!("{workspace_id}:{position}"),
        workspace_id: workspace_id.to_string(),
        repository_id: repository_id.to_string(),
        branch,
        mount_name,
        is_primary,
        position,
        created_at: None,
    }
}

fn workspace_from(id: &str, config: &WorkspaceConfig, repos: &[WorkspaceRepo]) -> Workspace {
    Workspace {
        id: id.to_string(),
        name: config.name.clone().unwrap_or_else(|| config.key.clone()),
        description: config.description.clone(),
        icon: config.icon.clone(),
        kind: match repos.len() {
            0 => WorkspaceKind::Blank,
            1 => WorkspaceKind::Single,
            _ => WorkspaceKind::Multi,
        },
        docker_image: config.docker_image.clone(),
        docker_access: config.docker_access,
        system_prompt: config.system_prompt.clone(),
        setup_commands: config.setup_commands.clone(),
        env_vars: config.env_vars.clone(),
        scripts: config.scripts.clone(),
        resources: config.resources.clone(),
        language_servers: config.language_servers.clone(),
        node_selector: config.node_selector.clone(),
        services: config.services.clone(),
        default_model: config.default_model.clone(),
        default_effort: config.default_effort.clone(),
        linear_team: config.linear_team.clone(),
        source: WorkspaceSource::Deployment,
        source_repository_id: None,
        source_key: Some(config.key.clone()),
        source_config_path: None,
        scope: Scope::Global,
        owner_user_id: None,
        run_as_user_id: None,
        created_by: None,
        deleted: false,
        created_at: None,
        updated_at: None,
    }
}

/// A stand-in for a referenced Workspace no entry declares any more, so the
/// Tasks still naming it keep a group to list under.
fn removed_workspace(id: &str) -> Workspace {
    Workspace {
        deleted: true,
        source_key: None,
        ..workspace_from(
            id,
            &WorkspaceConfig {
                key: id.to_string(),
                ..WorkspaceConfig::default()
            },
            &[],
        )
    }
}

/// The seeding a consumer's tests do in place of writing `workspaces` rows.
#[cfg(any(test, feature = "test-support"))]
impl WorkspaceCatalog {
    /// Whether the pool this catalog records through is closed.
    pub(crate) fn pool_closed(&self) -> bool {
        self.db.as_ref().is_some_and(DbPool::is_closed)
    }

    fn seeded_workspaces(&self) -> Vec<CatalogWorkspace> {
        self.seeded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Hold `workspace` with `repos` from now on, as if declared. A `deleted`
    /// one is dropped instead, as a removed entry is.
    pub fn seed(&self, workspace: Workspace, mut repos: Vec<WorkspaceRepo>) {
        repos.sort_by_key(|r| (!r.is_primary, r.position));
        let config = WorkspaceConfig {
            key: workspace.id.clone(),
            ..WorkspaceConfig::default()
        };
        let seeded = CatalogWorkspace {
            workspace,
            repos,
            config: Arc::new(config),
        };
        let mut all = self
            .seeded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        all.retain(|w| w.workspace.id != seeded.workspace.id);
        let mut snapshot = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = Snapshot {
            workspaces: Vec::new(),
            by_id: HashMap::new(),
            renamed: snapshot.renamed.clone(),
            skipped: snapshot.skipped.clone(),
            personal_skills: snapshot.personal_skills.clone(),
        };
        for w in snapshot
            .workspaces
            .iter()
            .filter(|w| w.workspace.id != seeded.workspace.id)
        {
            next.insert((**w).clone());
        }
        if !seeded.workspace.deleted {
            next.insert(seeded.clone());
            all.push(seeded);
        }
        *snapshot = Arc::new(next);
    }

    /// Seed `workspace` over the one it replaces, keeping its repos, and
    /// record its listing change as a redeploy's rebuild would. A `deleted`
    /// one is removed.
    pub async fn redeclare(&self, workspace: Workspace) {
        let id = workspace.id.clone();
        let repos = self
            .seeded_workspaces()
            .into_iter()
            .find(|w| w.workspace.id == id)
            .map_or_else(Vec::new, |w| w.repos);
        self.seed(workspace, repos);
        if let Some(db) = &self.db {
            record_changes(db, &[id]).await;
        }
    }

    /// Seed every Workspace `other` holds seeded, as a deployment restored
    /// onto a copy of its database still declares them.
    pub fn seed_from(&self, other: &Self) {
        for w in other.seeded_workspaces() {
            self.seed(w.workspace, w.repos);
        }
    }

    /// Place `repo` in the seeded Workspace it names.
    pub fn seed_repo(&self, repo: WorkspaceRepo) {
        let Some(seeded) = self
            .seeded_workspaces()
            .into_iter()
            .find(|w| w.workspace.id == repo.workspace_id)
        else {
            return;
        };
        let mut repos = seeded.repos;
        repos.retain(|r| r.id != repo.id);
        repos.push(repo);
        self.seed(seeded.workspace, repos);
    }

    /// Replace the config the seeded Workspace `id` resolves with.
    pub fn seed_config(&self, id: &str, config: WorkspaceConfig) {
        let mut all = self
            .seeded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(w) = all.iter_mut().find(|w| w.workspace.id == id) {
            w.config = Arc::new(config);
        }
        let mut snapshot = self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = Snapshot {
            workspaces: Vec::new(),
            by_id: HashMap::new(),
            renamed: snapshot.renamed.clone(),
            skipped: snapshot.skipped.clone(),
            personal_skills: snapshot.personal_skills.clone(),
        };
        for w in &snapshot.workspaces {
            next.insert(
                all.iter()
                    .find(|s| s.workspace.id == w.workspace.id)
                    .cloned()
                    .unwrap_or_else(|| (**w).clone()),
            );
        }
        *snapshot = Arc::new(next);
    }
}

#[async_trait]
impl WorkspaceDao for WorkspaceCatalog {
    async fn scripts_unscoped(
        &self,
        workspace_id: &str,
    ) -> Result<Option<Vec<ScriptConfig>>, sqlx::Error> {
        Ok(self
            .get(workspace_id)
            .map(|w| w.workspace.scripts.clone().unwrap_or_default()))
    }

    async fn find_by_id(
        &self,
        id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Workspace>, sqlx::Error> {
        Ok(self
            .current()
            .readable(ctx, id)
            .map(|w| w.workspace.clone()))
    }

    async fn list(&self, ctx: &ScopeContext) -> Result<Vec<Workspace>, sqlx::Error> {
        let mut listed: Vec<Workspace> = self
            .current()
            .workspaces
            .iter()
            .filter(|w| can_read(ctx, &w.workspace))
            .map(|w| w.workspace.clone())
            .collect();
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(listed)
    }

    async fn find_names_by_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<(String, String)>, sqlx::Error> {
        let snapshot = self.current();
        Ok(ids
            .iter()
            .filter_map(|id| Some((id.clone(), snapshot.get(id)?.workspace.name.clone())))
            .collect())
    }

    async fn list_readable_including(
        &self,
        ctx: &ScopeContext,
        also_include: &[String],
    ) -> Result<Vec<ListedWorkspace>, sqlx::Error> {
        let mut listed: Vec<ListedWorkspace> = self
            .current()
            .workspaces
            .iter()
            .map(|w| (can_read(ctx, &w.workspace), w))
            .filter(|(readable, w)| *readable || also_include.contains(&w.workspace.id))
            .map(|(readable, w)| ListedWorkspace {
                workspace: w.workspace.clone(),
                readable,
                checkouts: Vec::new(),
            })
            .collect();
        let snapshot = self.current();
        listed.extend(
            also_include
                .iter()
                .filter(|id| snapshot.get(id).is_none())
                .map(|id| ListedWorkspace {
                    workspace: removed_workspace(id),
                    readable: false,
                    checkouts: Vec::new(),
                }),
        );
        listed.sort_by(|a, b| a.workspace.name.cmp(&b.workspace.name));
        Ok(listed)
    }

    async fn find_by_repository(&self, repository_id: &str) -> Result<Vec<Workspace>, sqlx::Error> {
        let snapshot = self.current();
        let mut placing: Vec<(bool, usize, &Arc<CatalogWorkspace>)> = snapshot
            .workspaces
            .iter()
            .enumerate()
            .filter_map(|(i, w)| {
                let placed = w.repos.iter().filter(|r| r.repository_id == repository_id);
                let primary = placed.clone().any(|r| r.is_primary);
                placed.count().gt(&0).then_some((primary, i, w))
            })
            .collect();
        placing.sort_by_key(|(primary, i, _)| (!primary, *i));
        Ok(placing
            .into_iter()
            .map(|(_, _, w)| w.workspace.clone())
            .collect())
    }

    async fn find_repos(&self, workspace_id: &str) -> Result<Vec<WorkspaceRepo>, sqlx::Error> {
        Ok(self
            .get(workspace_id)
            .map_or_else(Vec::new, |w| w.repos.clone()))
    }

    async fn find_repos_for_workspaces(
        &self,
        workspace_ids: &[String],
    ) -> Result<Vec<WorkspaceRepo>, sqlx::Error> {
        let snapshot = self.current();
        Ok(workspace_ids
            .iter()
            .filter_map(|id| snapshot.get(id))
            .flat_map(|w| w.repos.iter().cloned())
            .collect())
    }

    async fn find_checkout_placements(
        &self,
        workspace_ids: &[String],
    ) -> Result<Vec<CheckoutPlacementRow>, sqlx::Error> {
        let placed: Vec<WorkspaceRepo> = {
            let snapshot = self.current();
            workspace_ids
                .iter()
                .filter_map(|id| snapshot.get(id))
                .flat_map(|w| w.repos.iter().cloned())
                .collect()
        };
        if placed.is_empty() {
            return Ok(Vec::new());
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "callers pass only ids the viewer may read"
        )]
        let sys = ScopeContext::system();
        let repositories: HashMap<String, Repository> = self
            .repositories
            .list_all(&sys)
            .await?
            .into_iter()
            .filter(|r| !r.deleted)
            .map(|r| (r.id.clone(), r))
            .collect();
        Ok(placed
            .into_iter()
            .filter_map(|placement| {
                let repository = repositories.get(&placement.repository_id)?;
                let remote_url = repository.remote.as_ref()?.url.clone();
                (!remote_url.is_empty()).then(|| CheckoutPlacementRow {
                    workspace_id: placement.workspace_id,
                    repository_id: placement.repository_id,
                    repository_name: repository.name.clone(),
                    remote_url,
                    mount_name: placement.mount_name,
                    is_primary: placement.is_primary,
                })
            })
            .collect())
    }

    async fn find_primary_repo(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceRepo>, sqlx::Error> {
        Ok(self
            .get(workspace_id)
            .and_then(|w| w.repos.first().cloned()))
    }

    async fn readable_primary_repository(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        Ok(self
            .current()
            .readable(ctx, workspace_id)
            .and_then(|w| w.repos.first().map(|r| r.repository_id.clone())))
    }

    async fn readable_repositories(
        &self,
        ctx: &ScopeContext,
        workspace_id: &str,
    ) -> Result<Vec<String>, sqlx::Error> {
        Ok(self
            .current()
            .readable(ctx, workspace_id)
            .map_or_else(Vec::new, |w| {
                w.repos.iter().map(|r| r.repository_id.clone()).collect()
            }))
    }
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
