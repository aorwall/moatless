//! Loop activation from the deployment's Helm `loops` list.

use std::collections::BTreeMap;
use std::sync::Arc;

use moatless_core::config::DeclaredLoop;
use moatless_ports::identity::UserResolver;
use moatless_workspace_ports::RepositoryReader;
use tracing::{info, warn};

use super::dao::LoopDao;
use super::models::ResolvedDeclaredLoop;

/// Makes the Loop tables match the declared `loops`; see
/// [`LoopDao::apply_declared_loops`] for what that changes.
pub struct DeclaredLoopActivation {
    loops: Arc<LoopDao>,
    users: Arc<dyn UserResolver>,
    repositories: Arc<dyn RepositoryReader>,
    declared: Vec<DeclaredLoop>,
}

impl DeclaredLoopActivation {
    pub(crate) fn new(
        loops: Arc<LoopDao>,
        users: Arc<dyn UserResolver>,
        repositories: Arc<dyn RepositoryReader>,
        declared: Vec<DeclaredLoop>,
    ) -> Self {
        Self {
            loops,
            users,
            repositories,
            declared,
        }
    }

    /// Resolve each entry and apply the result. An entry that resolves to no
    /// repository, user or Loop row is logged and skipped; a store failure is
    /// logged too, since activation must not stop the backend or a sync.
    pub async fn apply(&self) {
        if let Err(e) = self.try_apply().await {
            warn!(error = %e, "Applying the declared Loops failed; stored activation is unchanged");
        }
    }

    async fn try_apply(&self) -> Result<(), String> {
        // A later entry for the same Loop wins, rather than leaving the pick
        // to the database.
        let mut resolved: BTreeMap<(String, String), ResolvedDeclaredLoop> = BTreeMap::new();
        for entry in &self.declared {
            let repository = match self.repositories.global_by_remote_url(&entry.repo).await {
                Ok(Some(repository)) => repository,
                Ok(None) => {
                    warn!(repo = %entry.repo, loop_name = %entry.loop_name, "Declared Loop names no global repository; skipping");
                    continue;
                }
                Err(e) => return Err(format!("resolve repository {}: {e}", entry.repo)),
            };
            let repository_id = &repository.id;
            let user = match self.users.run_as_target(&entry.run_as).await {
                Ok(Some(user)) => user,
                Ok(None) => {
                    warn!(run_as = %entry.run_as, loop_name = %entry.loop_name, "Declared Loop names no user; skipping");
                    continue;
                }
                Err(e) => return Err(format!("resolve user {}: {e}", entry.run_as)),
            };
            resolved.insert(
                (repository_id.clone(), entry.loop_name.clone()),
                ResolvedDeclaredLoop {
                    source_repository_id: repository_id.clone(),
                    source_key: entry.loop_name.clone(),
                    run_as_user_id: user.id.to_string(),
                },
            );
        }

        let resolved: Vec<_> = resolved.into_values().collect();
        let applied = self
            .loops
            .apply_declared_loops(&resolved)
            .await
            .map_err(|e| e.to_string())?;
        for target in &resolved {
            let key = (
                target.source_repository_id.clone(),
                target.source_key.clone(),
            );
            if !applied.matched.contains(&key) {
                warn!(repository_id = %key.0, loop_name = %key.1, "Declared Loop has no synced LOOP.md yet; skipping");
            }
        }
        info!(
            active = applied.matched.len(),
            deactivated = applied.deactivated,
            tombstoned = applied.tombstoned,
            reset_to_git = applied.reset_to_git,
            "Applied the declared Loops"
        );
        Ok(())
    }
}
