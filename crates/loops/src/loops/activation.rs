//! Loop activation from the Helm `loops` list, held in memory by
//! [`LoopDao::declare`]: nothing about it is stored.
//!
//! Only bots run Loops: a person as a Loop's run-as user would lend their own
//! access to unattended work. This is the only place a run-as is resolved, so
//! its check holds the rule for every firing, `run_now` included.

use std::collections::BTreeMap;
use std::sync::Arc;

use moatless_core::config::DeclaredLoop;
use moatless_ports::identity::UserResolver;
use moatless_workspace_ports::RepositoryReader;
use tracing::{error, info, warn};

use super::dao::LoopDao;
use super::models::ResolvedDeclaredLoop;

const BOT_RULE: &str = "Only a bot may run a Loop; name a bot user as its `runAs`";

/// Resolves the declared `loops` into the set [`LoopDao::declare`] holds.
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

    /// Resolve each entry and declare the result. An entry that resolves to
    /// no repository or user is logged and skipped; a failed lookup is logged
    /// too and keeps the previous set, since activation must not stop the
    /// backend or a sync.
    pub async fn apply(&self) {
        if let Err(e) = self.try_apply(false).await {
            warn!(error = %e, "Resolving the declared Loops failed; the previous set stays");
        }
    }

    /// [`Self::apply`] on a timer, logging only a changed set. Each replica
    /// holds its own set, so this is what brings one whose startup lookup
    /// failed, or that missed another replica's sync, back in line.
    pub async fn refresh(&self) {
        if let Err(e) = self.try_apply(true).await {
            warn!(error = %e, "Refreshing the declared Loops failed; the previous set stays");
        }
    }

    async fn try_apply(&self, quiet_if_unchanged: bool) -> Result<(), String> {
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
            if !user.is_bot {
                error!(run_as = %entry.run_as, loop_name = %entry.loop_name, "{BOT_RULE}; refusing a person, so the Loop stays inactive");
                continue;
            }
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
        if !self.loops.declare(&resolved) && quiet_if_unchanged {
            return Ok(());
        }
        let synced = self
            .loops
            .matching_declared(&resolved)
            .await
            .map_err(|e| e.to_string())?;
        for target in &resolved {
            let key = (
                target.source_repository_id.clone(),
                target.source_key.clone(),
            );
            if !synced.contains(&key) {
                warn!(repository_id = %key.0, loop_name = %key.1, "Declared Loop has no synced LOOP.md yet");
            }
        }
        info!(
            declared = resolved.len(),
            synced = synced.len(),
            "Declared the Loops"
        );
        Ok(())
    }
}
