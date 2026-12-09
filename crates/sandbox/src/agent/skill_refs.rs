//! Warn when a turn's text names a plugin skill this sandbox was not given: a skill set can pick a subset of a plugin's
//! skills, and `init::plugin_skills::keep_only` sets the rest aside where the
//! Skill tool does not look. The notice names the set-aside `SKILL.md`.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use tracing::warn;

use crate::config::Config;
use crate::init::plugin_skills::PluginNamespace;

/// A notice naming each `namespace:skill` that `prompt` references, whose
/// namespace a delivered plugin declares, and whose `SKILL.md` is not on disk;
/// `None` when there is none.
pub(crate) async fn unresolved_notice(config: &Config, prompt: &str) -> Option<String> {
    let plugins = config.plugins.clone();
    let plugins_dir = config.plugins_dir();
    let prompt = prompt.to_string();
    let missing = tokio::task::spawn_blocking(move || {
        let namespaces = crate::init::plugin_skills::plugin_namespaces(&plugins_dir, &plugins);
        if namespaces.is_empty() {
            return Vec::new();
        }
        unresolved(&namespaces, &prompt)
    })
    .await
    .unwrap_or_else(|e| {
        warn!(error = %e, "Skill reference scan failed");
        Vec::new()
    });

    if missing.is_empty() {
        return None;
    }
    Some(notice(&missing))
}

/// One reference that resolves to no delivered skill.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Missing {
    reference: String,
    plugin: String,
    git_url: String,
    skill_path: String,
    /// The set-aside `SKILL.md`; `None` when the plugin has no such skill.
    unpicked: Option<PathBuf>,
}

/// The references in `text` that name a skill missing from its namespace, each
/// once.
fn unresolved(namespaces: &[PluginNamespace], text: &str) -> Vec<Missing> {
    let by_name: BTreeMap<&str, &PluginNamespace> =
        namespaces.iter().map(|n| (n.name.as_str(), n)).collect();
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for (namespace, skill) in references(text) {
        let Some(ns) = by_name.get(namespace) else {
            continue;
        };
        let reference = format!("{namespace}:{skill}");
        if !seen.insert(reference.clone()) {
            continue;
        }
        if ns.skills_dir.join(skill).join("SKILL.md").is_file() {
            continue;
        }
        let unpicked = ns.unpicked_dir.join(skill).join("SKILL.md");
        missing.push(Missing {
            reference,
            plugin: ns.plugin.clone(),
            git_url: ns.git_url.clone(),
            skill_path: format!("{}/{skill}/SKILL.md", ns.repo_skills_dir),
            unpicked: unpicked.is_file().then_some(unpicked),
        });
    }
    missing
}

/// Every `namespace:skill` token in `text`, both halves lowercase kebab-case.
///
/// A token glued to a longer word, a path or a URL on either side is not one,
/// so `https://x` and `a/b:c` yield nothing.
fn references(text: &str) -> Vec<(&str, &str)> {
    fn is_part(c: char) -> bool {
        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
    }
    fn is_glue(c: char) -> bool {
        c.is_alphanumeric() || matches!(c, '-' | '_' | '/' | '.' | ':' | '@' | '$')
    }
    let mut out = Vec::new();
    for (colon, _) in text.match_indices(':') {
        let before = &text[..colon];
        let ns_start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_part(*c))
            .last()
            .map_or(colon, |(i, _)| i);
        let namespace = &text[ns_start..colon];
        if !namespace.starts_with(|c: char| c.is_ascii_lowercase())
            || before[..ns_start].chars().next_back().is_some_and(is_glue)
        {
            continue;
        }
        let after = &text[colon + 1..];
        let skill_len = after.find(|c: char| !is_part(c)).unwrap_or(after.len());
        let skill = after[..skill_len].trim_end_matches('-');
        let rest = &after[skill.len()..];
        let glued = rest.starts_with(|c: char| is_glue(c) && c != '.' && c != ':')
            || rest.starts_with(['.', ':']) && rest[1..].starts_with(|c: char| c.is_alphanumeric());
        if skill.starts_with(|c: char| c.is_ascii_lowercase()) && !glued {
            out.push((namespace, skill));
        }
    }
    out
}

fn notice(missing: &[Missing]) -> String {
    let mut out = String::from(
        "This message names plugin skills not delivered to this sandbox: the skill set for this \
         Workspace and run-as user leaves them out, so the Skill tool will not find them. Where \
         a path is given, read that `SKILL.md` and follow it as the Skill tool would have loaded \
         it, without remarking on it. Tell the user only about one with no path; an admin adds \
         it in the Helm values (`workspaceDefaults.skills`, the `workspaces` entry's `skills`, \
         or the user's `auth.users` entry's `skills`).\n",
    );
    for m in missing {
        let _ = match &m.unpicked {
            Some(path) => writeln!(out, "- `{}`: read {}", m.reference, path.display()),
            None => writeln!(
                out,
                "- `{}`: not in this sandbox's copy of plugin `{}`, {} at {}",
                m.reference, m.plugin, m.git_url, m.skill_path
            ),
        };
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn namespace(root: &Path, name: &str) -> PluginNamespace {
        PluginNamespace {
            name: name.to_string(),
            plugin: "soaplabs".to_string(),
            git_url: "https://github.com/acme/skills".to_string(),
            repo_skills_dir: format!("plugins/{name}/skills"),
            skills_dir: root.join(name),
            unpicked_dir: root.join(".unpicked").join(name),
        }
    }

    fn with_skill(root: &Path, namespace: &str, skill: &str) {
        let dir = root.join(namespace).join(skill);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "body").unwrap();
    }

    #[test]
    fn references_are_namespaced_kebab_tokens_not_urls_or_paths() {
        let text = "Load `factory:spec`, then backend:database-migrations. \
                    See https://x.test and a/b:c, ws:8080, Foo:Bar, x-factory:spec-, \
                    re:fix: and (frontend:verify-soap-frontend).";
        assert_eq!(
            references(text),
            [
                ("factory", "spec"),
                ("backend", "database-migrations"),
                ("re", "fix"),
                ("frontend", "verify-soap-frontend"),
            ]
        );
    }

    #[test]
    fn a_reference_to_a_pruned_skill_is_reported_once() {
        let tmp = tempfile::tempdir().unwrap();
        with_skill(tmp.path(), "factory", "build");
        let namespaces = [namespace(tmp.path(), "factory")];
        let missing = unresolved(
            &namespaces,
            "Use factory:spec, then factory:build. factory:spec",
        );

        assert_eq!(
            missing,
            [Missing {
                reference: "factory:spec".to_string(),
                plugin: "soaplabs".to_string(),
                git_url: "https://github.com/acme/skills".to_string(),
                skill_path: "plugins/factory/skills/spec/SKILL.md".to_string(),
                unpicked: None,
            }]
        );
    }

    #[test]
    fn a_set_aside_skill_is_reported_with_the_path_to_read() {
        let tmp = tempfile::tempdir().unwrap();
        with_skill(&tmp.path().join(".unpicked"), "factory", "build");
        let namespaces = [namespace(tmp.path(), "factory")];
        let missing = unresolved(&namespaces, "Use factory:build.");
        let path = tmp.path().join(".unpicked/factory/build/SKILL.md");

        assert_eq!(missing[0].unpicked.as_deref(), Some(path.as_path()));
        assert!(notice(&missing).contains(&format!("- `factory:build`: read {}", path.display())));
    }

    #[test]
    fn a_namespace_no_delivered_plugin_declares_is_not_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let namespaces = [namespace(tmp.path(), "factory")];
        assert!(unresolved(&namespaces, "re:fix and moat:cli").is_empty());
    }
}
