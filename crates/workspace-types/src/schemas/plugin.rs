//! Plugin request/response types.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Plugin response.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PluginResponse {
    pub id: String,
    pub name: String,
    pub git_url: String,
    pub provider: crate::repository::SourceControlProviderKind,
    /// Always `deployment`. Deprecated: kept because a `moat` older than #1842,
    /// baked into sandbox images, fails to read a plugin without it.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(deprecated))]
    pub source: String,
    /// What the source called its current state at the last successful sync.
    /// Absent until a first sync succeeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced_version: Option<String>,
    /// When the deployment stopped declaring this plugin. Absent while it is
    /// live; a disabled plugin delivers no skills.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = DateTime))]
    pub disabled_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// One skill inside a plugin, as stored at the plugin's synced version.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct PluginSkillResponse {
    pub name: String,
    pub description: String,
    /// Path of the `SKILL.md` inside the plugin repository. Same contract as
    /// `SkillResponse::path`, which states what a reader does with it.
    pub path: String,
}

/// Who an activation applies to: everyone, one person, or one Workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum ActivationReach {
    /// The default position for everybody, declared in the deployment's
    /// `plugins.repositories`.
    Everyone,
    /// One person's own setting, declared in their `auth.users` entry, which
    /// overrides the default. Which person is carried alongside as `userId`.
    Personal,
    /// One Workspace's setting, which overrides both the default and a person's
    /// own — a Workspace can add a skill nobody turned on, or keep out one
    /// everybody has.
    ///
    /// Carried alongside as `workspaceId`, which is required.
    Workspace,
}

/// One declared activation record.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ActivationResponse {
    pub plugin_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    pub reach: ActivationReach,
    /// Whose record this is. Absent for the deployment-wide default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    /// Which Workspace's record this is. Absent for every other reach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub enabled: bool,
    /// Whether this record outranks every record that is not `always`.
    pub always: bool,
    /// Whether the skills this record decides frontload into every fresh agent
    /// session.
    pub frontload: bool,
}

/// What the calling user actually gets, after resolution.
#[derive(Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct EffectivePluginResponse {
    pub plugin_id: String,
    pub plugin_name: String,
    /// Never empty — a plugin with no picked skills is not delivered at all.
    pub skill_names: Vec<String>,
    /// The subset of `skillNames` that frontloads into every fresh agent
    /// session rather than waiting to be picked for a turn.
    #[serde(default)]
    pub frontload_skill_names: Vec<String>,
}

pub use crate::plugin::PluginDelivery;
