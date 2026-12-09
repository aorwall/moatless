//! Where a `moat gh` invocation goes: the typed proxy, `gh api`, or real `gh`.

use super::repo::{Origin, origin, origin_gh_repo, parse_repo_arg, registered_github};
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
    if let Some((sub, repo, rest)) = repo_flag_read(&args)
        && let Some(forge) = registered_github(client, &repo.0, &repo.1).await
    {
        return forge::run(client, cfg, &forge, sub, &rest, json).await;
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
/// repository, so a call carrying it reaches [`forge::run`] only through
/// [`repo_flag_read`].
fn forge_subcommand(args: &[String]) -> Option<&str> {
    let (noun, sub) = (args.first()?, args.get(1)?);
    let names_repo = args[2..]
        .iter()
        .any(|a| a == "-R" || a == "--repo" || a.starts_with("--repo=") || a.starts_with("-R"));
    (noun == "pr" && !names_repo).then_some(sub.as_str())
}

/// A `pr view` or `pr list` naming its repository with `-R` that the wrapped
/// read serves once `-R` is dropped: the `pr` subcommand, `(owner, name)` and
/// the remaining arguments.
fn repo_flag_read(args: &[String]) -> Option<(&str, (String, String), Vec<String>)> {
    let (noun, sub) = (args.first()?, args.get(1)?);
    if noun != "pr" {
        return None;
    }
    let mut repo = None;
    let mut rest = Vec::new();
    let mut it = args[2..].iter();
    while let Some(arg) = it.next() {
        let value = match arg.as_str() {
            "-R" | "--repo" => it.next().cloned(),
            a if a.starts_with("--repo=") => Some(a["--repo=".len()..].to_string()),
            a if a.starts_with("-R") => Some(a[2..].to_string()),
            _ => {
                rest.push(arg.clone());
                continue;
            }
        };
        repo = Some(parse_repo_arg(&value?)?);
    }
    let repo = repo?;
    forge::serves_github_read(sub, &rest).then_some((sub.as_str(), repo, rest))
}

#[cfg(test)]
mod tests {
    use super::{forge_subcommand, repo_flag_read};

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

    #[test]
    fn a_pr_read_naming_its_repository_goes_to_the_wrapped_read_without_the_flag() {
        let slug = || ("soaplabs".to_string(), "api".to_string());
        for line in [
            "pr view 7 -R soaplabs/api",
            "pr view --repo soaplabs/api 7",
            "pr view --repo=soaplabs/api 7",
            "pr view -Rsoaplabs/api 7",
        ] {
            let argv = args(line);
            let (sub, repo, rest) = repo_flag_read(&argv).expect(line);
            assert_eq!((sub, repo, rest), ("view", slug(), args("7")), "{line}");
        }
        let list = args("pr list -R soaplabs/api --head fix");
        assert_eq!(repo_flag_read(&list).unwrap().2, args("--head fix"));
        assert!(repo_flag_read(&args("pr view 7")).is_none(), "no flag");
        assert!(repo_flag_read(&args("pr view 7 --comments -R o/r")).is_none());
        assert!(
            repo_flag_read(&args("pr list -R o/r")).is_none(),
            "lists every PR"
        );
        assert!(repo_flag_read(&args("pr create -R o/r -t x")).is_none());
        assert!(repo_flag_read(&args("issue view 7 -R o/r")).is_none());
        assert!(repo_flag_read(&args("pr view 7 -R")).is_none());
    }
}
