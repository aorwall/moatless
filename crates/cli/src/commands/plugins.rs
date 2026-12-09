//! Plugin commands: list, skills, effective.
//!
//! A deployment declares its plugins in Helm (`plugins.repositories`) and who
//! gets which skill in `workspaceDefaults.skills`, each `workspaces` entry's
//! `skills` and each `auth.users` entry's `skills`.

use clap::Subcommand;
use moatless_workspace_types::schemas::plugin::PluginResponse;

use crate::client::{ClientError, MoatClient};
use crate::output;

#[derive(Subcommand)]
pub enum PluginAction {
    /// List the deployment's plugins
    List,
    /// List a plugin's skills, syncing from its source first
    Skills { plugin_id: String },
    /// What somebody actually gets, once defaults and their own records resolve
    Effective {
        /// Resolve as it would be in this workspace
        #[arg(long)]
        workspace: Option<String>,
        /// Whose delivery to resolve — an administrator's call; omit for your
        /// own
        #[arg(long)]
        user: Option<uuid::Uuid>,
    },
}

pub async fn run(client: &MoatClient, action: PluginAction, json: bool) -> Result<(), ClientError> {
    match action {
        PluginAction::List => {
            let plugins = client.api().list_plugins().await?;
            output::emit(json, &plugins, || format_plugin_list(&plugins));
        }
        PluginAction::Skills { plugin_id } => {
            let skills = client.api().list_plugin_skills(&plugin_id).await?;
            output::emit(json, &skills, || {
                let rows: Vec<Vec<String>> = skills
                    .iter()
                    .map(|s| vec![s.name.clone(), s.path.clone(), s.description.clone()])
                    .collect();
                output::print_table(&["NAME", "PATH", "DESCRIPTION"], &rows);
            });
        }
        PluginAction::Effective { workspace, user } => {
            let plugins = client
                .api()
                .list_effective_plugins(
                    workspace.as_deref(),
                    user.map(|id| id.to_string()).as_deref(),
                )
                .await?;
            output::emit(json, &plugins, || {
                let rows: Vec<Vec<String>> = plugins
                    .iter()
                    .map(|p| {
                        vec![
                            p.plugin_id.clone(),
                            p.plugin_name.clone(),
                            p.skill_names.join(", "),
                            p.frontload_skill_names.join(", "),
                        ]
                    })
                    .collect();
                output::print_table(&["ID", "NAME", "SKILLS", "FRONTLOADED"], &rows);
            });
        }
    }
    Ok(())
}

fn format_plugin_list(plugins: &[PluginResponse]) {
    let rows: Vec<Vec<String>> = plugins
        .iter()
        .map(|p| {
            vec![
                p.id.clone(),
                p.name.clone(),
                p.git_url.clone(),
                p.synced_version.clone().unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();

    output::print_table(&["ID", "NAME", "GIT_URL", "SYNCED"], &rows);
}

#[cfg(test)]
mod tests {
    use super::PluginAction;

    /// `PluginAction` is a `Subcommand`, so parsing it standalone needs a
    /// `Parser` to hang it off.
    #[derive(clap::Parser)]
    struct TestCli {
        #[command(subcommand)]
        action: PluginAction,
    }

    #[test]
    fn a_user_that_is_not_a_uuid_is_refused_before_the_request() {
        assert!(
            <TestCli as clap::Parser>::try_parse_from(["moat", "effective", "--user", "alice"])
                .is_err(),
            "a login is not a user id; catching it here saves a round trip"
        );
    }
}
