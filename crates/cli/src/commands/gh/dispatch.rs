//! Where a `moat gh` invocation goes: the typed proxy, `gh api`, or real `gh`.

use super::repo::{Origin, origin, origin_gh_repo};
use super::token::github_token_for_gh;
use super::typed::{self, TypedInvocation};
use super::{api, forge, pr_edit, pr_view, process, run_logs, stack, task_footer};
use crate::client::MoatClient;
use crate::config::Config;

/// `moat pr <args>`: the same command as `moat gh pr <args>`.
pub async fn run_pr(
    client: &MoatClient,
    cfg: &Config,
    args: Vec<String>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    run(
        client,
        cfg,
        std::iter::once("pr".to_string()).chain(args).collect(),
        json,
    )
    .await
}

pub async fn run(
    client: &MoatClient,
    cfg: &Config,
    args: Vec<String>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(sub) = forge_subcommand(&args) {
        match origin(client).await {
            Ok(Origin::Forge(repo)) => {
                return forge::run(client, cfg, &repo, sub, &args[2..], json).await;
            }
            Ok(Origin::ProxiedGithub(repo)) if forge::serves_github_read(sub, &args[2..]) => {
                return forge::run(client, cfg, &repo, sub, &args[2..], json).await;
            }
            _ => {}
        }
    }
    match typed::parse_typed(&args) {
        Some(TypedInvocation::PrCreate(a)) => typed::run_pr_create(client, cfg, a, json).await,
        Some(TypedInvocation::Comment(a)) => typed::run_comment(client, cfg, a, json).await,
        Some(TypedInvocation::PrReply(a)) => typed::run_pr_reply(client, cfg, a, json).await,
        Some(TypedInvocation::PrView(a)) => {
            let gh_repo = origin_gh_repo(client, cfg).await;
            pr_view::run(
                &a,
                github_token_for_gh(cfg.github_token_set).as_deref(),
                gh_repo.as_deref(),
            )
        }
        Some(TypedInvocation::PrEdit(a)) => {
            pr_edit::run(
                client,
                a,
                github_token_for_gh(cfg.github_token_set).as_deref(),
                cfg.gh_repo.as_deref(),
            )
            .await
        }
        Some(TypedInvocation::RunLog(a)) => {
            let gh_repo = origin_gh_repo(client, cfg).await;
            run_logs::run(
                &a,
                github_token_for_gh(cfg.github_token_set).as_deref(),
                gh_repo.as_deref(),
            )
        }
        Some(TypedInvocation::Stack(a)) => stack::run_stack(client, cfg, a, json).await,
        Some(TypedInvocation::Refused(reason)) => Err(reason.into()),
        Some(TypedInvocation::Help(text)) => {
            print!("{text}");
            Ok(())
        }
        None if args.first().is_some_and(|a| a == "api") => {
            let args = run_logs::allow_escape_sequences(&args).unwrap_or(args);
            let gh_repo = origin_gh_repo(client, cfg).await;
            api::run_api(client, cfg, &args, gh_repo.as_deref()).await
        }
        None => {
            let gh_repo = origin_gh_repo(client, cfg).await;
            let call =
                task_footer::keep_task_footer(args, cfg.github_token_set, gh_repo.as_deref())?;
            process::passthrough(cfg, &call.args, gh_repo.as_deref())
        }
    }
}

/// The `pr` subcommand a non-GitHub origin may serve: `-R` names a GitHub
/// repository, so a call carrying it never reaches [`forge::run`].
fn forge_subcommand(args: &[String]) -> Option<&str> {
    let (noun, sub) = (args.first()?, args.get(1)?);
    let names_repo = args[2..]
        .iter()
        .any(|a| a == "-R" || a == "--repo" || a.starts_with("--repo=") || a.starts_with("-R"));
    (noun == "pr" && !names_repo).then_some(sub.as_str())
}

#[cfg(test)]
mod tests {
    use super::forge_subcommand;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn only_a_pr_call_without_a_repo_flag_may_go_to_another_provider() {
        assert_eq!(forge_subcommand(&args("pr create -t x")), Some("create"));
        assert_eq!(forge_subcommand(&args("pr create -R acme/api")), None);
        assert_eq!(forge_subcommand(&args("pr view --repo=acme/api 3")), None);
        assert_eq!(forge_subcommand(&args("issue comment 3")), None);
        assert_eq!(forge_subcommand(&args("pr")), None);
    }
}
