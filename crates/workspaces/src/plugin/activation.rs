//! What a person actually gets in a Workspace: declared skill sets in, picked
//! skills out.
//!
//! Resolution is pure — it takes the declarations and the stored skills and
//! returns the effective set, touching neither the database, the network nor
//! the filesystem. Applying the result to a plugin's files is the sandbox's
//! job, in `init::plugin_skills`.

use std::collections::BTreeSet;
use std::sync::Arc;

use moatless_types::plugin::{DeclaredWorkspaceSkills, DefaultSkills, UserSkills, WorkspaceSkills};

/// The skill set a Workspace declares: everybody's defaults, and its own
/// entry's `skills` on top.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceSkillSet {
    pub defaults: Arc<DefaultSkills>,
    /// `None` for a Workspace without `skills`, or one nobody declared.
    pub entry: Option<DeclaredWorkspaceSkills>,
}

impl WorkspaceSkillSet {
    /// The plugins `self` or `user` names, the only ones worth syncing.
    pub fn named_plugins(&self, user: Option<&UserSkills>) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = self.defaults.keys().cloned().collect();
        names.extend(self.entry.iter().flat_map(|e| e.keys().cloned()));
        names.extend(user.iter().flat_map(|u| u.keys().cloned()));
        names
    }
}

/// One stored skill as resolution sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSkill {
    pub name: String,
    /// The sub-plugin a `<group>/*` selector matches: the directory holding
    /// the skill's `skills/` folder in a marketplace plugin.
    pub group: Option<String>,
}

/// A plugin and the skills stored for it. A plugin that has been removed is
/// not in the list, which is why a declaration naming one cannot resurrect it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSkills {
    pub plugin_id: String,
    pub plugin_name: String,
    pub skills: Vec<StoredSkill>,
}

/// The skills one plugin contributes, and how they arrive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedSkills {
    /// Always non-empty: a plugin with no picked skills is not delivered.
    pub names: Vec<String>,
    /// The subset of [`names`](Self::names) to frontload. A skill nobody
    /// delivers cannot be frontloaded, so this never names one outside it.
    pub frontloaded: Vec<String>,
}

/// One plugin a person gets, and which of its skills come with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPlugin {
    pub plugin_id: String,
    pub skills: PickedSkills,
}

/// The group of the skill whose `SKILL.md` sits at `path`, as in
/// `plugins/<group>/skills/<name>/SKILL.md`.
fn skill_group(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let at = parts.iter().rposition(|p| *p == "skills")?;
    at.checked_sub(1).map(|i| parts[i].to_string())
}

/// Whether one declared name selects `skill`: its name, `<group>/*` for its
/// group, or `*` for every skill.
fn selects(name: &str, skill: &StoredSkill) -> bool {
    if name == "*" {
        return true;
    }
    match name.strip_suffix("/*") {
        Some(group) => skill.group.as_deref() == Some(group),
        None => name == skill.name,
    }
}

fn any_selects(names: &[String], skill: &StoredSkill) -> bool {
    names.iter().any(|n| selects(n, skill))
}

/// What one person gets in one Workspace.
///
/// Highest first: the Workspace's `remove`, the person's `skills` (`remove`
/// beating `add`), then the Workspace's list or the defaults plus its `add`.
/// A skill is frontloaded when it is on and a level frontloads it.
pub fn resolve(
    plugins: &[PluginSkills],
    workspace: &WorkspaceSkillSet,
    user: Option<&UserSkills>,
) -> Vec<ResolvedPlugin> {
    let none = Vec::new();
    let mut resolved = Vec::new();
    for plugin in plugins {
        let defaults = workspace.defaults.get(&plugin.plugin_name).unwrap_or(&none);
        let entry = workspace
            .entry
            .as_ref()
            .and_then(|e| e.get(&plugin.plugin_name));
        let mine = user.and_then(|u| u.get(&plugin.plugin_name));

        let mut names = Vec::new();
        let mut frontloaded = Vec::new();
        for skill in &plugin.skills {
            let (hard_off, in_set, ws_frontload) = match entry {
                Some(WorkspaceSkills::Only(list)) => (false, any_selects(list, skill), false),
                Some(WorkspaceSkills::Change(c)) => (
                    any_selects(&c.remove, skill),
                    any_selects(defaults, skill)
                        || any_selects(&c.add, skill)
                        || any_selects(&c.frontload, skill),
                    any_selects(&c.frontload, skill),
                ),
                None => (false, any_selects(defaults, skill), false),
            };
            let user_frontload = mine.is_some_and(|c| any_selects(&c.frontload, skill));
            let on = !hard_off
                && match mine {
                    Some(c) if any_selects(&c.remove, skill) => false,
                    Some(c) if any_selects(&c.add, skill) || user_frontload => true,
                    _ => in_set,
                };
            if on {
                names.push(skill.name.clone());
                if ws_frontload || user_frontload {
                    frontloaded.push(skill.name.clone());
                }
            }
        }
        if !names.is_empty() {
            resolved.push(ResolvedPlugin {
                plugin_id: plugin.plugin_id.clone(),
                skills: PickedSkills { names, frontloaded },
            });
        }
    }
    resolved
}

/// Group stored skills into the shape [`resolve`] wants, then resolve. Kept
/// next to the rules it feeds so the grouping cannot drift from them.
pub fn resolve_declared(
    plugins: &[crate::plugin::models::Plugin],
    skills: &[crate::plugin::models::PluginSkill],
    workspace: &WorkspaceSkillSet,
    user: Option<&UserSkills>,
) -> Vec<ResolvedPlugin> {
    let plugin_skills: Vec<PluginSkills> = plugins
        .iter()
        .map(|p| PluginSkills {
            plugin_id: p.id.clone(),
            plugin_name: p.name.clone(),
            skills: skills
                .iter()
                .filter(|s| s.plugin_id == p.id)
                .map(|s| StoredSkill {
                    name: s.name.clone(),
                    group: skill_group(&s.path),
                })
                .collect(),
        })
        .collect();
    let mut resolved = resolve(&plugin_skills, workspace, user);
    with_prompt_skills(&plugin_skills, &mut resolved);
    resolved
}

/// The plugin holding the skills every task's system prompt tells the agent
/// to load (`crates/tasks/src/agent/prompt.rs`).
const PROMPT_SKILLS_PLUGIN: &str = "moatless-skills";
const PROMPT_SKILLS: [&str; 3] = ["artifacts", "artifact-design", "artifact-diagramming"];

/// Add [`PROMPT_SKILLS`] to [`PROMPT_SKILLS_PLUGIN`]'s picks whatever the
/// declarations say, deliberately: the prompt names them unconditionally, so a
/// workspace that picks other skills would otherwise get "Unknown skill".
fn with_prompt_skills(plugin_skills: &[PluginSkills], resolved: &mut Vec<ResolvedPlugin>) {
    let Some(plugin) = plugin_skills
        .iter()
        .find(|p| p.plugin_name == PROMPT_SKILLS_PLUGIN)
    else {
        return;
    };
    let index = if let Some(index) = resolved
        .iter()
        .position(|r| r.plugin_id == plugin.plugin_id)
    {
        index
    } else {
        resolved.push(ResolvedPlugin {
            plugin_id: plugin.plugin_id.clone(),
            skills: PickedSkills {
                names: Vec::new(),
                frontloaded: Vec::new(),
            },
        });
        resolved.len() - 1
    };
    let names = &mut resolved[index].skills.names;
    *names = plugin
        .skills
        .iter()
        .map(|s| &s.name)
        .filter(|s| names.contains(s) || PROMPT_SKILLS.contains(&s.as_str()))
        .cloned()
        .collect();
    if names.is_empty() {
        resolved.remove(index);
    }
}

/// Read what one person gets in `workspace_id`, or with none in particular
/// the defaults alone.
///
/// The one read the effective-plugins endpoint, skill list and provisioning
/// share, so display and sandbox cannot drift. It does not sync: stored skill
/// names can be stale until [`crate::ports::WorkspaceProjection`] syncs.
pub async fn resolve_for(
    plugins: &crate::plugin::Plugins,
    user_id: Option<uuid::Uuid>,
    workspace_id: Option<&str>,
) -> Result<Vec<(crate::plugin::models::Plugin, PickedSkills)>, sqlx::Error> {
    Ok(resolve_with_deselected_for(plugins, user_id, workspace_id)
        .await?
        .0)
}

/// [`resolve_for`], plus the plugins [`deselected`] names.
pub async fn resolve_with_deselected_for(
    plugins: &crate::plugin::Plugins,
    user_id: Option<uuid::Uuid>,
    workspace_id: Option<&str>,
) -> Result<
    (
        Vec<(crate::plugin::models::Plugin, PickedSkills)>,
        Vec<crate::plugin::models::Plugin>,
    ),
    sqlx::Error,
> {
    let store = plugins.store();
    let registered = store.list_all().await?;
    if registered.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let skills = store.list_all_skills().await?;
    let catalog = plugins.catalog();
    let personal = user_id.and_then(|user| catalog.personal_skills(user));
    let workspace = catalog.skill_set(workspace_id);

    // Resolved over the live plugins but deselected over all of them, so a
    // sandbox already holding a disabled plugin is told to remove it.
    let live: Vec<_> = registered
        .iter()
        .filter(|p| p.disabled_at.is_none())
        .cloned()
        .collect();
    let resolved = resolve_declared(&live, &skills, &workspace, personal.as_deref());
    let removed = deselected(&registered, &skills, &resolved)
        .into_iter()
        .cloned()
        .collect();
    let picked = resolved
        .into_iter()
        .filter_map(|r| {
            registered
                .iter()
                .find(|p| p.id == r.plugin_id)
                .map(|p| (p.clone(), r.skills))
        })
        .collect();
    Ok((picked, removed))
}

/// The registered plugins with stored skills that `resolved` picks none of.
///
/// A plugin with no stored skills is never deselected: a sync that could not
/// read it leaves it there, and a sandbox told to remove it would delete a
/// copy whose skills nobody turned off.
pub fn deselected<'a>(
    registered: &'a [crate::plugin::models::Plugin],
    skills: &[crate::plugin::models::PluginSkill],
    resolved: &[ResolvedPlugin],
) -> Vec<&'a crate::plugin::models::Plugin> {
    registered
        .iter()
        .filter(|p| skills.iter().any(|s| s.plugin_id == p.id))
        .filter(|p| !resolved.iter().any(|r| r.plugin_id == p.id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_types::plugin::SkillChanges;

    fn skill(name: &str, group: Option<&str>) -> StoredSkill {
        StoredSkill {
            name: name.to_string(),
            group: group.map(str::to_string),
        }
    }

    /// Plugin `soaplabs` with skills `a`, `b` in group `general` and `x`, `y`
    /// in group `factory`, and plugin `tm` with `t`.
    fn catalog() -> Vec<PluginSkills> {
        vec![
            PluginSkills {
                plugin_id: "p1".into(),
                plugin_name: "soaplabs".into(),
                skills: vec![
                    skill("a", Some("general")),
                    skill("b", Some("general")),
                    skill("x", Some("factory")),
                    skill("y", Some("factory")),
                ],
            },
            PluginSkills {
                plugin_id: "p2".into(),
                plugin_name: "tm".into(),
                skills: vec![skill("t", None)],
            },
        ]
    }

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    fn defaults(entries: &[(&str, &[&str])]) -> Arc<DefaultSkills> {
        Arc::new(
            entries
                .iter()
                .map(|(p, names)| ((*p).to_string(), strings(names)))
                .collect(),
        )
    }

    fn changes(add: &[&str], remove: &[&str], frontload: &[&str]) -> SkillChanges {
        SkillChanges {
            add: strings(add),
            remove: strings(remove),
            frontload: strings(frontload),
        }
    }

    fn with_entry(
        defaults: Arc<DefaultSkills>,
        plugin: &str,
        skills: WorkspaceSkills,
    ) -> WorkspaceSkillSet {
        WorkspaceSkillSet {
            defaults,
            entry: Some([(plugin.to_string(), skills)].into_iter().collect()),
        }
    }

    fn user(plugin: &str, c: SkillChanges) -> UserSkills {
        [(plugin.to_string(), c)].into_iter().collect()
    }

    fn names(resolved: &[ResolvedPlugin], plugin_id: &str) -> Vec<String> {
        resolved
            .iter()
            .find(|r| r.plugin_id == plugin_id)
            .map_or_default(|r| r.skills.names.clone())
    }

    fn frontloaded(resolved: &[ResolvedPlugin], plugin_id: &str) -> Vec<String> {
        resolved
            .iter()
            .find(|r| r.plugin_id == plugin_id)
            .map_or_default(|r| r.skills.frontloaded.clone())
    }

    #[test]
    fn nothing_is_delivered_without_a_declaration() {
        let resolved = resolve(&catalog(), &WorkspaceSkillSet::default(), None);
        assert!(resolved.is_empty());
    }

    #[test]
    fn every_workspace_starts_from_the_defaults() {
        let ws = WorkspaceSkillSet {
            defaults: defaults(&[("soaplabs", &["general/*"]), ("tm", &["*"])]),
            entry: None,
        };
        let resolved = resolve(&catalog(), &ws, None);
        assert_eq!(names(&resolved, "p1"), vec!["a", "b"]);
        assert_eq!(names(&resolved, "p2"), vec!["t"]);
    }

    #[test]
    fn a_workspace_adds_to_the_defaults_without_repeating_them() {
        let ws = with_entry(
            defaults(&[("soaplabs", &["general/*"])]),
            "soaplabs",
            WorkspaceSkills::Change(changes(&["factory/*"], &[], &[])),
        );
        assert_eq!(
            names(&resolve(&catalog(), &ws, None), "p1"),
            vec!["a", "b", "x", "y"]
        );
    }

    #[test]
    fn a_workspace_list_replaces_the_defaults_for_that_plugin_only() {
        let ws = WorkspaceSkillSet {
            defaults: defaults(&[("soaplabs", &["general/*"]), ("tm", &["*"])]),
            entry: Some(
                [(
                    "soaplabs".to_string(),
                    WorkspaceSkills::Only(strings(&["x"])),
                )]
                .into_iter()
                .collect(),
            ),
        };
        let resolved = resolve(&catalog(), &ws, None);
        assert_eq!(names(&resolved, "p1"), vec!["x"]);
        assert_eq!(
            names(&resolved, "p2"),
            vec!["t"],
            "a plugin the entry leaves out keeps its defaults"
        );
    }

    #[test]
    fn a_person_adds_skills_wherever_they_work() {
        let ws = WorkspaceSkillSet {
            defaults: defaults(&[("soaplabs", &["a"])]),
            entry: None,
        };
        let theirs = user("soaplabs", changes(&["b"], &[], &[]));
        assert_eq!(
            names(&resolve(&catalog(), &ws, Some(&theirs)), "p1"),
            vec!["a", "b"]
        );
        let replaced = with_entry(
            defaults(&[]),
            "soaplabs",
            WorkspaceSkills::Only(strings(&["x"])),
        );
        assert_eq!(
            names(&resolve(&catalog(), &replaced, Some(&theirs)), "p1"),
            vec!["b", "x"],
            "a person's own skill survives a Workspace that replaces the set"
        );
    }

    #[test]
    fn a_person_removes_a_skill_the_workspace_set_gives_them() {
        let ws = with_entry(
            defaults(&[("soaplabs", &["general/*"])]),
            "soaplabs",
            WorkspaceSkills::Change(changes(&["x"], &[], &[])),
        );
        let theirs = user("soaplabs", changes(&[], &["x", "a"], &[]));
        assert_eq!(
            names(&resolve(&catalog(), &ws, Some(&theirs)), "p1"),
            vec!["b"]
        );
    }

    #[test]
    fn a_workspace_remove_beats_a_person_who_adds_the_skill() {
        let ws = with_entry(
            defaults(&[]),
            "soaplabs",
            WorkspaceSkills::Change(changes(&[], &["factory/*"], &[])),
        );
        let theirs = user("soaplabs", changes(&["x"], &[], &["y"]));
        assert!(
            resolve(&catalog(), &ws, Some(&theirs)).is_empty(),
            "a Workspace has to be able to keep a skill out"
        );
    }

    #[test]
    fn remove_beats_add_on_the_same_level() {
        let ws = with_entry(
            defaults(&[]),
            "soaplabs",
            WorkspaceSkills::Change(changes(&["general/*"], &["b"], &[])),
        );
        assert_eq!(names(&resolve(&catalog(), &ws, None), "p1"), vec!["a"]);
        let theirs = user("soaplabs", changes(&["factory/*"], &["y"], &[]));
        assert_eq!(
            names(
                &resolve(&catalog(), &WorkspaceSkillSet::default(), Some(&theirs)),
                "p1"
            ),
            vec!["x"]
        );
    }

    #[test]
    fn frontload_adds_the_skill_and_frontloads_it() {
        let theirs = user("soaplabs", changes(&[], &[], &["a"]));
        let resolved = resolve(&catalog(), &WorkspaceSkillSet::default(), Some(&theirs));
        assert_eq!(names(&resolved, "p1"), vec!["a"]);
        assert_eq!(frontloaded(&resolved, "p1"), vec!["a"]);

        let ws = with_entry(
            defaults(&[]),
            "soaplabs",
            WorkspaceSkills::Change(changes(&[], &[], &["x"])),
        );
        let resolved = resolve(&catalog(), &ws, None);
        assert_eq!(names(&resolved, "p1"), vec!["x"]);
        assert_eq!(frontloaded(&resolved, "p1"), vec!["x"]);
    }

    #[test]
    fn a_removed_skill_is_neither_delivered_nor_frontloaded() {
        let ws = with_entry(
            defaults(&[]),
            "soaplabs",
            WorkspaceSkills::Change(changes(&[], &["a"], &[])),
        );
        let theirs = user("soaplabs", changes(&[], &[], &["a"]));
        assert!(resolve(&catalog(), &ws, Some(&theirs)).is_empty());
    }

    #[test]
    fn a_workspace_frontload_reaches_only_skills_that_stay_on() {
        let ws = with_entry(
            defaults(&[("soaplabs", &["a"])]),
            "soaplabs",
            WorkspaceSkills::Change(changes(&[], &[], &["a"])),
        );
        let theirs = user("soaplabs", changes(&[], &["a"], &[]));
        assert!(
            resolve(&catalog(), &ws, Some(&theirs)).is_empty(),
            "the person's remove outranks the Workspace's set, frontload included"
        );
    }

    #[test]
    fn a_name_the_plugin_no_longer_has_is_inert() {
        let ws = WorkspaceSkillSet {
            defaults: defaults(&[("soaplabs", &["gone", "nowhere/*"]), ("missing", &["*"])]),
            entry: None,
        };
        assert!(resolve(&catalog(), &ws, None).is_empty());
    }

    #[test]
    fn a_group_is_the_directory_holding_the_skills_folder() {
        assert_eq!(
            skill_group("plugins/factory/skills/build/SKILL.md").as_deref(),
            Some("factory")
        );
        assert_eq!(skill_group("skills/build/SKILL.md"), None);
        assert_eq!(skill_group(""), None);
    }

    #[test]
    fn named_plugins_cover_every_level() {
        let ws = with_entry(
            defaults(&[("soaplabs", &["a"])]),
            "tm",
            WorkspaceSkills::Only(strings(&["t"])),
        );
        let theirs = user("extra", changes(&["z"], &[], &[]));
        assert_eq!(
            ws.named_plugins(Some(&theirs))
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["extra", "soaplabs", "tm"]
        );
    }

    fn registered_plugin(id: &str) -> crate::plugin::models::Plugin {
        crate::plugin::models::Plugin {
            id: id.to_string(),
            name: id.to_string(),
            git_url: format!("https://github.com/acme/{id}"),
            provider: moatless_workspace_types::repository::SourceControlProviderKind::Github,
            synced_version: None,
            synced_at: None,
            disabled_at: None,
            created_at: None,
            updated_at: None,
        }
    }

    fn stored(plugin_id: &str, names: &[&str]) -> Vec<crate::plugin::models::PluginSkill> {
        names
            .iter()
            .map(|name| crate::plugin::models::PluginSkill {
                plugin_id: plugin_id.to_string(),
                name: (*name).to_string(),
                description: String::new(),
                path: format!("plugins/{plugin_id}/skills/{name}/SKILL.md"),
            })
            .collect()
    }

    #[test]
    fn a_workspace_that_picks_another_plugin_still_gets_the_prompts_skills() {
        let registered = vec![
            registered_plugin("general"),
            registered_plugin(PROMPT_SKILLS_PLUGIN),
        ];
        let mut skills = stored("general", &["linear", "notion"]);
        skills.extend(stored(
            PROMPT_SKILLS_PLUGIN,
            &["artifact-design", "artifacts", "code-review", "pr-review"],
        ));

        let only_linear = resolve_declared(
            &registered,
            &skills,
            &WorkspaceSkillSet {
                defaults: defaults(&[("general", &["linear"])]),
                entry: None,
            },
            None,
        );
        assert_eq!(names(&only_linear, "general"), vec!["linear"]);
        assert_eq!(
            names(&only_linear, PROMPT_SKILLS_PLUGIN),
            vec!["artifact-design", "artifacts"]
        );

        let with_review = resolve_declared(
            &registered,
            &skills,
            &with_entry(
                defaults(&[]),
                PROMPT_SKILLS_PLUGIN,
                WorkspaceSkills::Change(changes(&["pr-review"], &[], &[])),
            ),
            None,
        );
        assert_eq!(
            names(&with_review, PROMPT_SKILLS_PLUGIN),
            vec!["artifact-design", "artifacts", "pr-review"]
        );
    }

    #[test]
    fn a_group_selects_skills_by_their_stored_path() {
        let registered = vec![registered_plugin("soaplabs")];
        let skills = vec![
            crate::plugin::models::PluginSkill {
                plugin_id: "soaplabs".into(),
                name: "build".into(),
                description: String::new(),
                path: "plugins/factory/skills/build/SKILL.md".into(),
            },
            crate::plugin::models::PluginSkill {
                plugin_id: "soaplabs".into(),
                name: "linear".into(),
                description: String::new(),
                path: "plugins/general/skills/linear/SKILL.md".into(),
            },
        ];
        let resolved = resolve_declared(
            &registered,
            &skills,
            &WorkspaceSkillSet {
                defaults: defaults(&[("soaplabs", &["factory/*"])]),
                entry: None,
            },
            None,
        );
        assert_eq!(names(&resolved, "soaplabs"), vec!["build"]);
    }

    #[test]
    fn a_plugin_is_deselected_only_when_it_has_stored_skills_and_none_picked() {
        let registered = vec![
            registered_plugin("kept"),
            registered_plugin("dropped"),
            registered_plugin("unread"),
        ];
        let mut skills = stored("kept", &["a"]);
        skills.extend(stored("dropped", &["b"]));
        let resolved = vec![ResolvedPlugin {
            plugin_id: "kept".to_string(),
            skills: PickedSkills {
                names: vec!["a".to_string()],
                frontloaded: Vec::new(),
            },
        }];
        let removed: Vec<_> = deselected(&registered, &skills, &resolved)
            .into_iter()
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(
            removed,
            vec!["dropped"],
            "`unread` has no stored skills, so leaving it out says nothing \
             about whether anybody turned it off"
        );
    }
}
