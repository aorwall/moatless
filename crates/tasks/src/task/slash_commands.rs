//! The commands a harness offered a Task's session, as it reported them at
//! start-up, stored in `task_slash_commands`: what T3's `/` menu lists.

use moatless_core::db::DbPool;
use moatless_types::agent::Harness;
use serde::{Deserialize, Serialize};

use super::slash_commands_dao;

/// One command a prompt may start with, as `/name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedSlashCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "argumentHint")]
    pub argument_hint: String,
}

/// The reported lists, one per Task and harness.
pub struct SlashCommandReports {
    db: DbPool,
}

impl SlashCommandReports {
    pub(crate) fn new(db: DbPool) -> Self {
        Self { db }
    }

    /// Replace what `harness` last reported for `task_id`.
    pub async fn record(
        &self,
        task_id: &str,
        harness: Harness,
        commands: &[ReportedSlashCommand],
    ) -> Result<(), sqlx::Error> {
        slash_commands_dao::upsert(&self.db, task_id, harness, commands).await
    }

    /// Per harness, what `task_id` reported, else the newest report among
    /// `user_id`'s Tasks in `workspace_id`: a draft, or a Task whose session
    /// has not started, lists what the user's last session there offered.
    pub async fn for_workspace(
        &self,
        workspace_id: &str,
        task_id: Option<&str>,
        user_id: &str,
    ) -> Result<Vec<(Harness, Vec<ReportedSlashCommand>)>, sqlx::Error> {
        let rows = slash_commands_dao::newest(&self.db, workspace_id, task_id, user_id).await?;
        Ok(rows
            .into_iter()
            .filter_map(|(harness, commands)| {
                let harness = Harness::parse(&harness)?;
                let commands = serde_json::from_value(commands)
                    .inspect_err(|error| {
                        tracing::warn!(%error, %harness, "Stored slash commands do not decode");
                    })
                    .ok()?;
                Some((harness, commands))
            })
            .collect())
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "slash_commands_db_tests.rs"]
mod slash_commands_db_tests;
