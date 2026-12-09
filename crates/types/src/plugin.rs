//! Plugin skill declarations as the deployment's Helm values write them.
//!
//! A name in any list is a skill, `<group>/*` for every skill of one
//! sub-plugin of a marketplace plugin, or `*` for every skill of the plugin.

use std::collections::BTreeMap;

/// One level's changes to the skills it inherits, for one plugin.
///
/// Unknown fields fail the load rather than read a misspelt `remove` as
/// nothing removed.
///
/// arch-allow(floor-type-admission): `DeclaredUser` names it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillChanges {
    #[serde(default)]
    pub add: Vec<String>,
    /// Beats `add` and `frontload` on the same level.
    #[serde(default)]
    pub remove: Vec<String>,
    /// Adds each skill too, and pastes its body into every fresh session.
    #[serde(default)]
    pub frontload: Vec<String>,
}

/// A Workspace's skills for one plugin: a list replaces the inherited set,
/// [`SkillChanges`] changes it.
///
/// arch-allow(floor-type-admission): `WorkspaceConfig` names it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(untagged)]
pub enum WorkspaceSkills {
    Only(Vec<String>),
    Change(SkillChanges),
}

/// Skill changes by plugin name, as an `auth.users` entry's `skills` declares
/// them.
///
/// arch-allow(floor-type-admission): `DeclaredUser` names it.
pub type UserSkills = BTreeMap<String, SkillChanges>;

/// A Workspace's skills by plugin name.
pub type DeclaredWorkspaceSkills = BTreeMap<String, WorkspaceSkills>;

/// The skills every Workspace starts from, by plugin name.
pub type DefaultSkills = BTreeMap<String, Vec<String>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_plugin_takes_a_list_or_changes() {
        let parse = |json: &str| serde_json::from_str::<DeclaredWorkspaceSkills>(json);
        let only = parse(r#"{"soaplabs":["infra/*","grafana"]}"#).unwrap();
        assert_eq!(
            only["soaplabs"],
            WorkspaceSkills::Only(vec!["infra/*".into(), "grafana".into()])
        );
        let change = parse(r#"{"soaplabs":{"add":["factory/*"],"frontload":["x"]}}"#).unwrap();
        assert_eq!(
            change["soaplabs"],
            WorkspaceSkills::Change(SkillChanges {
                add: vec!["factory/*".into()],
                remove: vec![],
                frontload: vec!["x".into()],
            })
        );
        assert!(
            parse(r#"{"soaplabs":{"adds":["x"]}}"#).is_err(),
            "a misspelt key would change nothing"
        );
    }
}
