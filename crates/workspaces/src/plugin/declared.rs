//! The skill changes each person declares, from their `auth.users` entry.
//!
//! Nothing is stored; the Workspace catalog resolves each person's sign-in
//! key to their account on every rebuild.

use moatless_core::config::DeclaredPlugin;
use moatless_types::plugin::{DefaultSkills, UserSkills};
use moatless_types::user::DeclaredUser;

/// Each declaring person's skill changes, by sign-in key.
#[derive(Debug, Clone, Default)]
pub struct DeclaredUserSkills {
    personal: Vec<(String, UserSkills)>,
}

impl DeclaredUserSkills {
    /// Warns about `skills` naming a plugin `plugins` does not declare, in an
    /// `auth.users` entry or in `defaults`, which would otherwise be dropped
    /// unseen.
    pub fn new(
        plugins: &[DeclaredPlugin],
        users: &[DeclaredUser],
        defaults: &DefaultSkills,
    ) -> Self {
        let declared = |name: &String| plugins.iter().any(|p| &p.name == name);
        for name in defaults.keys().filter(|n| !declared(n)) {
            tracing::warn!(
                plugin = %name,
                "workspaceDefaults.skills names a plugin plugins.repositories does not declare; ignoring it"
            );
        }
        for (entry, user) in users.iter().enumerate() {
            for name in user.skills.keys().filter(|n| !declared(n)) {
                tracing::warn!(
                    entry,
                    plugin = %name,
                    "An auth.users entry's skills name a plugin plugins.repositories does not declare; ignoring it"
                );
            }
        }
        Self {
            personal: users
                .iter()
                .filter(|u| !u.skills.is_empty())
                .filter_map(|u| Some((u.sign_in_key()?, u.skills.clone())))
                .collect(),
        }
    }

    /// Each declaring person's sign-in key and skill changes.
    pub(crate) fn personal(&self) -> impl Iterator<Item = (&str, &UserSkills)> {
        self.personal
            .iter()
            .map(|(key, skills)| (key.as_str(), skills))
    }
}
