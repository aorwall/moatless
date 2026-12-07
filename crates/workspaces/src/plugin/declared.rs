//! The activation records the deployment declares, the only ones there are.
//!
//! Everyone's come from `plugins.repositories`, each person's from their
//! `auth.users` entry. Nothing is stored; the Workspace catalog resolves each
//! person's sign-in key to their account on every rebuild.

use std::collections::BTreeMap;

use moatless_core::config::DeclaredPlugin;
use moatless_types::plugin::DeclaredPluginRecords;
use moatless_types::user::DeclaredUser;

use super::activation::{Activation, Reach};
use super::models::Plugin;

/// Records by plugin name.
pub type RecordsByPlugin = BTreeMap<String, DeclaredPluginRecords>;

/// Everyone's records, and each declaring person's by sign-in key.
#[derive(Debug, Clone, Default)]
pub struct DeclaredActivations {
    everyone: RecordsByPlugin,
    personal: Vec<(String, RecordsByPlugin)>,
}

impl DeclaredActivations {
    /// Warns about a personal record naming a plugin `plugins` does not declare,
    /// which would otherwise be dropped unseen.
    pub fn new(plugins: &[DeclaredPlugin], users: &[DeclaredUser]) -> Self {
        for (entry, user) in users.iter().enumerate() {
            for name in user.plugins.keys() {
                if !plugins.iter().any(|p| &p.name == name) {
                    tracing::warn!(
                        entry,
                        plugin = %name,
                        "An auth.users entry names a plugin plugins.repositories does not declare; ignoring it"
                    );
                }
            }
        }
        Self {
            everyone: plugins
                .iter()
                .map(|p| {
                    let records = DeclaredPluginRecords {
                        activation: p.activation,
                        skills: p.skills.clone(),
                    };
                    (p.name.clone(), records)
                })
                .collect(),
            personal: users
                .iter()
                .filter(|u| !u.plugins.is_empty())
                .filter_map(|u| Some((u.sign_in_key()?, u.plugins.clone())))
                .collect(),
        }
    }

    pub(crate) fn everyone(&self) -> &RecordsByPlugin {
        &self.everyone
    }

    /// Each declaring person's sign-in key and records.
    pub(crate) fn personal(&self) -> impl Iterator<Item = (&str, &RecordsByPlugin)> {
        self.personal
            .iter()
            .map(|(key, records)| (key.as_str(), records))
    }
}

/// `records` as [`Activation`]s at `reach`, for the plugins `plugins` holds;
/// a record naming another plugin is dropped.
pub(crate) fn activations(
    plugins: &[Plugin],
    records: &RecordsByPlugin,
    reach: Reach,
) -> Vec<Activation> {
    let mut out = Vec::new();
    for plugin in plugins {
        let Some(declared) = records.get(&plugin.name) else {
            continue;
        };
        let whole = declared.activation.map(|flags| (None, flags));
        let skills = declared
            .skills
            .iter()
            .map(|(skill, flags)| (Some(skill.clone()), *flags));
        out.extend(
            whole
                .into_iter()
                .chain(skills)
                .map(|(skill_name, flags)| Activation {
                    plugin_id: plugin.id.clone(),
                    skill_name,
                    reach,
                    enabled: flags.enabled,
                    always: flags.always,
                    frontload: flags.frontload,
                }),
        );
    }
    out
}
