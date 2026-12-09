//! Workspace commands: list, get and scripts.
//!
//! A Workspace is declared only in the deployment's Helm `workspaces` values.

use clap::Subcommand;
use moatless_workspace_types::schemas::workspace::{ScriptConfig, WorkspaceResponse};

use crate::client::{ClientError, MoatClient};
use crate::output;

#[derive(Subcommand)]
pub enum WorkspaceAction {
    /// List workspaces
    List,
    /// Get workspace details
    Get { workspace_id: String },
    /// Show a workspace's scripts; each becomes a Run button in the chat
    /// header's Project actions, or runs via `moat tasks scripts run`.
    /// Declare them under `scripts` in the Workspace's Helm `workspaces` entry.
    Scripts {
        #[command(subcommand)]
        action: WorkspaceScriptAction,
    },
}

#[derive(Subcommand)]
pub enum WorkspaceScriptAction {
    /// List the workspace's declared scripts
    List { workspace_id: String },
}

pub async fn run(
    client: &MoatClient,
    action: WorkspaceAction,
    json: bool,
) -> Result<(), ClientError> {
    match action {
        WorkspaceAction::List => {
            let workspaces = client.api().list_workspaces().await?;
            output::emit(json, &workspaces, || format_workspace_list(&workspaces));
        }
        WorkspaceAction::Get { workspace_id } => {
            let ws = client.api().get_workspace(&workspace_id).await?;
            output::emit(json, &ws, || format_workspace_detail(&ws));
        }
        WorkspaceAction::Scripts { action } => {
            run_workspace_scripts(client, action, json).await?;
        }
    }
    Ok(())
}

async fn run_workspace_scripts(
    client: &MoatClient,
    action: WorkspaceScriptAction,
    json: bool,
) -> Result<(), ClientError> {
    match action {
        WorkspaceScriptAction::List { workspace_id } => {
            let ws = client.api().get_workspace(&workspace_id).await?;
            let scripts = ws.project("scripts", |w| w.scripts.unwrap_or_default());
            if json && scripts.raw().is_null() {
                output::print_json_typed(&serde_json::json!([]));
            } else if json {
                output::print_json(&scripts);
            } else if scripts.is_empty() {
                println!("No scripts declared on workspace {workspace_id}.");
            } else {
                format_scripts_list(&scripts);
            }
        }
    }
    Ok(())
}

/// One line per script this workspace declares.
pub(crate) fn format_scripts_list(scripts: &[ScriptConfig]) {
    let rows: Vec<Vec<String>> = scripts
        .iter()
        .map(|s| {
            vec![
                s.name.clone(),
                s.label.clone().unwrap_or_default(),
                summarize_command(&s.command),
                s.port.map_or_default(|p| p.to_string()),
                if s.run_on_start { "yes" } else { "" }.to_string(),
            ]
        })
        .collect();
    output::print_table(&["NAME", "LABEL", "COMMAND", "PORT", "ON START"], &rows);
}

/// A multi-line command folded onto one line for a table (display only — the
/// stored command is untouched).
pub(crate) fn summarize_command(command: &str) -> String {
    let one_line = command.replace('\n', " \u{23ce} ");
    if one_line.chars().count() > 60 {
        format!("{}...", one_line.chars().take(57).collect::<String>())
    } else {
        one_line
    }
}

fn format_workspace_list(workspaces: &[WorkspaceResponse]) {
    let rows: Vec<Vec<String>> = workspaces
        .iter()
        .map(|w| {
            vec![
                w.id.clone(),
                w.name.clone(),
                w.kind.clone(),
                w.source.clone(),
            ]
        })
        .collect();
    output::print_table(&["ID", "NAME", "KIND", "SOURCE"], &rows);
}

fn format_workspace_detail(w: &WorkspaceResponse) {
    println!("ID:          {}", w.id);
    println!("Name:        {}", w.name);
    if let Some(ref d) = w.description {
        println!("Description: {d}");
    }
    println!("Kind:        {}", w.kind);
    println!("Scope:       {}", w.scope);
    if let Some(ref owner) = w.owner_user_id {
        println!("Owner:       {owner}");
    }

    println!("Source:      {}", w.source);
    if let Some(ref path) = w.source_config_path {
        println!("Config path: {path}");
    }
    if let Some(ref repo_id) = w.source_repository_id {
        println!("Source repo: {repo_id}");
    }
    if let Some(ref key) = w.source_key {
        println!("Source key:  {key}");
    }

    if let Some(ref img) = w.docker_image {
        println!("Docker image: {img}");
    }
    if let Some(docker_access) = w.docker_access {
        println!("Docker access: {docker_access}");
    }
    if let Some(ref profile) = w.profile {
        println!("Profile: {profile}");
    }
    if let Some(labels) = w.node_selector.as_ref().filter(|s| !s.is_empty()) {
        let rendered: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!("Node selector: {}", rendered.join(","));
    }
    if let Some(ref prompt) = w.system_prompt {
        let preview: String = prompt.chars().take(80).collect();
        let ellipsis = if prompt.len() > 80 { "…" } else { "" };
        println!("System prompt: {preview}{ellipsis}");
    }
    if !w.repos.is_empty() {
        println!("Repos ({}):", w.repos.len());
        for r in &w.repos {
            let primary = if r.is_primary { " [primary]" } else { "" };
            let branch = r.branch.as_deref().unwrap_or("default");
            println!("  {} branch={branch}{primary}", r.repository_id);
        }
    }
    if let Some(ref servers) = w.language_servers {
        let ids: Vec<&str> = servers.iter().map(|s| s.as_str()).collect();
        println!(
            "Language servers: {}",
            if ids.is_empty() {
                "none".to_string()
            } else {
                ids.join(", ")
            }
        );
    }
    if let Some(ref cmds) = w.setup_commands
        && !cmds.is_empty()
    {
        println!("Setup commands:");
        for cmd in cmds {
            println!("  - {cmd}");
        }
    }
}
