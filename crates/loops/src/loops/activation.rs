//! Loop activation from the Helm `loops` list, and the startup run-as check.
//!
//! Only bots run Loops: a person as a Loop's run-as user would lend their own
//! access to unattended work. [`LoopDao::apply_declared_loops`] is the only
//! writer of a Loop's run-as, so these two checks hold the rule for every
//! firing, `run_now` included, that reads it.

use std::collections::BTreeMap;
use std::sync::Arc;

use moatless_core::config::DeclaredLoop;
use moatless_ports::identity::UserResolver;
use moatless_workspace_ports::RepositoryReader;
use tracing::{error, info, warn};

use super::dao::LoopDao;
use super::models::ResolvedDeclaredLoop;

/// What a person named as a Loop's run-as user meets; the deployment's choice
/// is `crate::compose::PERSON_RUN_AS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonRunAs {
    /// Warn, and activate and start as before.
    Logged,
    /// Skip the entry at activation, and refuse to start.
    Refused,
}

const BOT_RULE: &str = "Only a bot may run a Loop; name a bot user as its `runAs`";

/// Makes the Loop tables match the declared `loops`; see
/// [`LoopDao::apply_declared_loops`] for what that changes.
pub struct DeclaredLoopActivation {
    loops: Arc<LoopDao>,
    users: Arc<dyn UserResolver>,
    repositories: Arc<dyn RepositoryReader>,
    declared: Vec<DeclaredLoop>,
    person_run_as: PersonRunAs,
}

impl DeclaredLoopActivation {
    pub(crate) fn new(
        loops: Arc<LoopDao>,
        users: Arc<dyn UserResolver>,
        repositories: Arc<dyn RepositoryReader>,
        declared: Vec<DeclaredLoop>,
        person_run_as: PersonRunAs,
    ) -> Self {
        Self {
            loops,
            users,
            repositories,
            declared,
            person_run_as,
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
            if !user.is_bot {
                if self.person_run_as == PersonRunAs::Refused {
                    error!(run_as = %entry.run_as, loop_name = %entry.loop_name, "{BOT_RULE}; refusing a person, so the Loop stays inactive");
                    continue;
                }
                warn!(run_as = %entry.run_as, loop_name = %entry.loop_name, "{BOT_RULE}; a person will be refused in the next release");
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

/// The startup check that every live Loop with a run-as user runs as a bot.
///
/// Covers what activation cannot: a run-as stored before the bot rule, kept
/// while Helm `loops` is unset.
pub struct LoopRunAsCheck {
    loops: Arc<LoopDao>,
    users: Arc<dyn UserResolver>,
    person_run_as: PersonRunAs,
}

impl LoopRunAsCheck {
    pub(crate) fn new(
        loops: Arc<LoopDao>,
        users: Arc<dyn UserResolver>,
        person_run_as: PersonRunAs,
    ) -> Self {
        Self {
            loops,
            users,
            person_run_as,
        }
    }

    /// `Err` names each Loop run as a person, or a user that no longer exists,
    /// when [`PersonRunAs::Refused`]; under `Logged` each is a warning and a
    /// store failure is too.
    pub async fn check(&self) -> Result<(), String> {
        let found = match self.people_running_loops().await {
            Ok(found) => found,
            Err(e) if self.person_run_as == PersonRunAs::Logged => {
                warn!(error = %e, "Checking that only bots run Loops failed");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if found.is_empty() {
            return Ok(());
        }
        if self.person_run_as == PersonRunAs::Refused {
            return Err(format!("{BOT_RULE}: {}", found.join("; ")));
        }
        for loop_ in &found {
            warn!(loop_ = %loop_, "{BOT_RULE}; the backend will refuse to start in the next release");
        }
        Ok(())
    }

    async fn people_running_loops(&self) -> Result<Vec<String>, String> {
        let stored = self
            .loops
            .stored_run_as()
            .await
            .map_err(|e| format!("list Loop run-as users: {e}"))?;
        let mut found = Vec::new();
        for (id, name, user_id) in stored {
            let user = self
                .users
                .run_as_target(&user_id)
                .await
                .map_err(|e| format!("resolve user {user_id}: {e}"))?;
            match user {
                Some(user) if user.is_bot => {}
                Some(user) => found.push(format!("{name} ({id}) runs as {}", user.login)),
                None => found.push(format!("{name} ({id}) runs as missing user {user_id}")),
            }
        }
        Ok(found)
    }
}
