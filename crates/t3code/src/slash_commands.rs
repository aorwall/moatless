//! The commands T3's `/` menu lists per harness: each passes through Moatless
//! verbatim as the prompt's first word, so only a command that works without
//! a terminal is listed.

use moatless_types::agent::Harness;
use serde_json::{Value, json};

use crate::ports::HarnessSlashCommand;

/// Claude commands left out of the menu: T3 owns `/model` and `/clear` and
/// sets effort and fast mode on the model, and the rest need the TUI or are
/// the CLI's own plumbing.
const CLAUDE_WITHHELD: &[&str] = &[
    "agents",
    "auto-mode-setup",
    "clear",
    "color",
    "config",
    "effort",
    "fast",
    "focus",
    "heapdump",
    "login",
    "logout",
    "model",
    "rename",
    "workflow-launch-exec",
];

/// What Claude lists before any session of the viewer's in the Workspace has
/// reported its own commands.
const CLAUDE_BASELINE: &[(&str, &str, &str)] = &[
    (
        "compact",
        "Clear conversation history but keep a summary in context",
        "<optional custom summarization instructions>",
    ),
    ("context", "Show current context usage", ""),
    (
        "goal",
        "Set a goal Claude keeps working toward until it is met",
        "[<condition> | clear]",
    ),
    (
        "init",
        "Initialize a new CLAUDE.md file with codebase documentation",
        "",
    ),
    (
        "security-review",
        "Complete a security review of the pending changes on the current branch",
        "",
    ),
    ("usage", "Show session cost, duration and plan usage", ""),
];

/// `harness`'s menu, in the shape `ServerProviderSlashCommand` decodes from,
/// from what a session `reported`, else the harness's own baseline.
pub(crate) fn published(harness: Harness, reported: Option<&[HarnessSlashCommand]>) -> Vec<Value> {
    match harness {
        Harness::ClaudeCode => claude(reported),
        Harness::Codex | Harness::Pi | Harness::MiniSwe | Harness::Acp => Vec::new(),
    }
}

fn claude(reported: Option<&[HarnessSlashCommand]>) -> Vec<Value> {
    let baseline: Vec<HarnessSlashCommand> = CLAUDE_BASELINE
        .iter()
        .map(|(name, description, hint)| HarnessSlashCommand {
            name: (*name).to_string(),
            description: (*description).to_string(),
            argument_hint: (*hint).to_string(),
        })
        .collect();
    // Upstream lists `/compact` whatever the CLI reports, and so does this.
    let compact = baseline.iter().find(|command| command.name == "compact");
    let listed = reported.unwrap_or(&baseline);
    let mut seen = std::collections::HashSet::new();
    compact
        .into_iter()
        .chain(listed)
        .filter(|command| {
            let name = command.name.trim();
            !name.is_empty() && !name.starts_with("__") && !CLAUDE_WITHHELD.contains(&name)
        })
        .filter(|command| seen.insert(command.name.trim().to_lowercase()))
        .map(contract)
        .collect()
}

/// The contract refuses an empty `description` or `hint`, so a command that
/// reports none omits the key.
fn contract(command: &HarnessSlashCommand) -> Value {
    let mut published = json!({ "name": command.name.trim() });
    let description = command.description.trim();
    if !description.is_empty() {
        published["description"] = json!(description);
    }
    let hint = command.argument_hint.trim();
    if !hint.is_empty() {
        published["input"] = json!({ "hint": hint });
    }
    published
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str, description: &str, hint: &str) -> HarnessSlashCommand {
        HarnessSlashCommand {
            name: name.to_string(),
            description: description.to_string(),
            argument_hint: hint.to_string(),
        }
    }

    fn names(listed: &[Value]) -> Vec<&str> {
        listed
            .iter()
            .map(|command| command["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn claude_lists_what_its_session_reported_less_what_needs_a_terminal() {
        let reported = [
            command("model", "Set the model", ""),
            command("goal", "Set a goal", "[<condition> | clear]"),
            command("__remote-workflow", "", ""),
            command("review-pr", "Review a pull request", ""),
        ];

        let listed = published(Harness::ClaudeCode, Some(&reported));

        assert_eq!(names(&listed), vec!["compact", "goal", "review-pr"]);
        assert_eq!(
            listed[1]["input"],
            json!({ "hint": "[<condition> | clear]" })
        );
        assert!(listed[2].get("input").is_none());
    }

    #[test]
    fn claude_lists_its_baseline_before_any_session_reported() {
        let listed = published(Harness::ClaudeCode, None);

        assert!(names(&listed).contains(&"goal"));
        assert_eq!(names(&listed)[0], "compact");
        assert!(
            listed
                .iter()
                .all(|command| command.get("description").is_some())
        );
    }

    #[test]
    fn a_command_reported_without_a_description_omits_the_key() {
        let listed = published(Harness::ClaudeCode, Some(&[command("deploy", " ", "")]));

        assert_eq!(listed[1], json!({ "name": "deploy" }));
    }

    #[test]
    fn a_harness_that_runs_no_command_lists_none() {
        for harness in [Harness::Codex, Harness::Pi, Harness::MiniSwe, Harness::Acp] {
            assert!(published(harness, None).is_empty(), "{harness}");
        }
    }
}
