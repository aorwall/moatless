//! Plugin domain types — DB row structs.

use chrono::{DateTime, Utc};
use moatless_workspace_types::repository::SourceControlProviderKind;

/// Row from the `plugins` table.
#[derive(sqlx::FromRow, Debug, Clone)]
pub struct Plugin {
    pub id: String,
    pub name: String,
    pub git_url: String,
    /// The provider `git_url` is read through.
    #[sqlx(try_from = "String")]
    pub provider: SourceControlProviderKind,
    /// What the source called its current state at the last successful sync —
    /// for GitHub, the default branch's head commit SHA. `None` until a first
    /// sync succeeds.
    pub synced_version: Option<String>,
    pub synced_at: Option<DateTime<Utc>>,
    /// Set while the plugin is no longer declared. A disabled
    /// plugin resolves to no skills; its own skills and activations are kept.
    pub disabled_at: Option<DateTime<Utc>>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// Row from the `plugin_skills` table — one skill inside a plugin, as read out
/// of the plugin's content at the version recorded on its `Plugin`.
#[derive(sqlx::FromRow, Debug, Clone, PartialEq, Eq)]
pub struct PluginSkill {
    pub plugin_id: String,
    pub name: String,
    pub description: String,
    /// Plugin-relative path of the `SKILL.md`. Empty for a row written before
    /// the column existed, until the plugin next syncs.
    pub path: String,
}
