//! `moat pr` through the backend's `/api/v1/repositories/{id}/pull-requests`,
//! which acts as the task's run-as user so no token reaches the pod: every
//! call on a repository GitHub does not host, and the reads
//! [`serves_github_read`] names on one it does.

use clap::Parser;
use moatless_api_client::WithRaw;
use moatless_api_schemas::pull_requests::{
    CreatePullRequestRequest, EditPullRequestRequest, ListPullRequestsQuery,
    PullRequestCheckResponse, PullRequestChecksQuery, PullRequestCommentRequest,
    PullRequestResponse, ViewPullRequestQuery,
};

use super::repo::{ForgeRepo, current_git_branch};
use super::typed::{CommentArgs, PrCreateArgs, read_body, required_body, with_argv0};
use crate::client::MoatClient;
use crate::commands::CommandExit;
use crate::config::Config;
use crate::output;

/// `moat pr view`.
#[derive(Parser, Debug)]
#[command(name = "moat pr view")]
struct ViewArgs {
    /// Pull request number. Defaults to the current branch's.
    number: Option<u64>,
    /// Accepted for `gh` compatibility; the body is always shown.
    #[arg(long)]
    comments: bool,
    #[arg(long = "task")]
    task: Option<String>,
    #[arg(long)]
    json: bool,
}

/// `moat pr edit`.
#[derive(Parser, Debug)]
#[command(name = "moat pr edit")]
struct EditArgs {
    number: u64,
    #[arg(long, short = 't')]
    title: Option<String>,
    #[arg(long, short = 'b', conflicts_with = "body_file")]
    body: Option<String>,
    #[arg(long = "body-file", short = 'F')]
    body_file: Option<std::path::PathBuf>,
    #[arg(long, short = 'B')]
    base: Option<String>,
    #[arg(long = "task")]
    task: Option<String>,
    #[arg(long)]
    json: bool,
}

/// `moat pr checks`.
#[derive(Parser, Debug)]
#[command(name = "moat pr checks")]
struct ChecksArgs {
    /// Pull request number. Defaults to the current branch's.
    number: Option<u64>,
    /// Only the checks the base branch requires.
    #[arg(long)]
    required: bool,
    /// Print the end of each failed check's job log (Forgejo Actions).
    #[arg(long = "log-failed")]
    log_failed: bool,
    #[arg(long = "task")]
    task: Option<String>,
    #[arg(long)]
    json: bool,
}

/// `moat pr list`.
#[derive(Parser, Debug)]
#[command(name = "moat pr list")]
struct ListArgs {
    /// Head branch. Defaults to the current branch.
    #[arg(long, short = 'H')]
    head: Option<String>,
    #[arg(long = "task")]
    task: Option<String>,
    #[arg(long)]
    json: bool,
}

/// Run `pr <sub> <rest>` against `forge`.
pub(super) async fn run(
    client: &MoatClient,
    cfg: &Config,
    forge: &ForgeRepo,
    sub: &str,
    rest: &[String],
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let argv = with_argv0(rest);
    match sub {
        "create" => {
            create(
                client,
                cfg,
                forge,
                parse(PrCreateArgs::try_parse_from(argv))?,
                json,
            )
            .await
        }
        "comment" => {
            comment(
                client,
                cfg,
                forge,
                parse(CommentArgs::try_parse_from(argv))?,
                json,
            )
            .await
        }
        "view" => {
            view(
                client,
                cfg,
                forge,
                parse(ViewArgs::try_parse_from(argv))?,
                json,
            )
            .await
        }
        "edit" => {
            edit(
                client,
                cfg,
                forge,
                parse(EditArgs::try_parse_from(argv))?,
                json,
            )
            .await
        }
        "checks" => {
            checks(
                client,
                cfg,
                forge,
                parse(ChecksArgs::try_parse_from(argv))?,
                json,
            )
            .await
        }
        "list" => {
            list(
                client,
                cfg,
                forge,
                parse(ListArgs::try_parse_from(argv))?,
                json,
            )
            .await
        }
        other => Err(format!(
            "`moat pr {other}` is not supported on {} yet; \
             it serves create, comment, view, edit, list and checks",
            forge.provider
        )
        .into()),
    }
}

/// Whether a GitHub `pr <sub> <rest>` asks only what the backend's wrapped
/// read answers, so a Sealed task can read it with no token: `view` by number
/// without `--comments`, and `list` naming its head, since `gh pr list` lists
/// them all. A branch-form `view` stays with real `gh`: the typed route finds
/// only open pull requests, so a merged one would fail rather than show.
pub(super) fn serves_github_read(sub: &str, rest: &[String]) -> bool {
    let argv = with_argv0(rest);
    match sub {
        "view" => ViewArgs::try_parse_from(argv).is_ok_and(|a| !a.comments && a.number.is_some()),
        "list" => ListArgs::try_parse_from(argv).is_ok_and(|a| a.head.is_some()),
        _ => false,
    }
}

/// A clap parse, with `--help` printed and exiting as clap does.
fn parse<T>(parsed: Result<T, clap::Error>) -> Result<T, Box<dyn std::error::Error>> {
    parsed.map_err(|e| {
        if e.kind() == clap::error::ErrorKind::DisplayHelp {
            e.exit()
        }
        e.render().to_string().into()
    })
}

fn task_id(cfg: &Config, flag: Option<String>) -> Option<String> {
    flag.or_else(|| cfg.task_id().map(str::to_string))
}

async fn create(
    client: &MoatClient,
    cfg: &Config,
    forge: &ForgeRepo,
    args: PrCreateArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !args.labels.is_empty() || !args.reviewers.is_empty() {
        return Err(format!(
            "`--label` and `--reviewer` are GitHub-only; {} pull requests take neither yet",
            forge.provider
        )
        .into());
    }
    let req = CreatePullRequestRequest {
        title: args.title,
        body: read_body(args.body, args.body_file.as_deref())?,
        head: match args.head {
            Some(head) => head,
            None => current_git_branch()?,
        },
        base: args.base,
        draft: args.draft,
        task_id: task_id(cfg, args.task),
        close_task_on_close: args.close_task_on_close,
    };
    let resp = client
        .api()
        .create_pull_request(&forge.repository_id, &req)
        .await
        .map_err(|e| failed(forge, e))?;
    output::emit(json || args.json, &resp, || {
        let verb = if resp.opened_existing {
            "PR already open"
        } else {
            "PR created"
        };
        println!("{verb}: {}", resp.pull_request.html_url);
        if let Some(binding) = &resp.binding_id {
            println!("Bound to task via: {binding}");
        }
    });
    Ok(())
}

async fn comment(
    client: &MoatClient,
    cfg: &Config,
    forge: &ForgeRepo,
    args: CommentArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let req = PullRequestCommentRequest {
        body: required_body(args.body, args.body_file.as_deref())?,
        task_id: task_id(cfg, args.task),
    };
    let resp = client
        .api()
        .comment_on_pull_request(&forge.repository_id, args.number, &req)
        .await
        .map_err(|e| failed(forge, e))?;
    output::emit(json || args.json, &resp, || {
        println!("Comment posted: {}", resp.html_url);
    });
    Ok(())
}

async fn view(
    client: &MoatClient,
    cfg: &Config,
    forge: &ForgeRepo,
    args: ViewArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let task_id = task_id(cfg, args.task);
    let number = match args.number {
        Some(number) => number,
        None => current_number(client, forge, task_id.clone()).await?,
    };
    let pr = client
        .api()
        .view_pull_request(
            &forge.repository_id,
            number,
            &ViewPullRequestQuery { task_id },
        )
        .await
        .map_err(|e| failed(forge, e))?;
    output::emit(json || args.json, &pr, || print!("{}", render(&pr)));
    Ok(())
}

/// Prints as `gh pr checks` does off a terminal, and exits as it does: 1
/// when a check failed, 8 when one is still pending.
async fn checks(
    client: &MoatClient,
    cfg: &Config,
    forge: &ForgeRepo,
    args: ChecksArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let task_id = task_id(cfg, args.task);
    let number = match args.number {
        Some(number) => number,
        None => current_number(client, forge, task_id.clone()).await?,
    };
    let (mut checks, mut raw) = client
        .api()
        .pull_request_checks(
            &forge.repository_id,
            number,
            &PullRequestChecksQuery {
                task_id,
                log_failed: args.log_failed,
            },
        )
        .await
        .map_err(|e| failed(forge, e))?
        .project("checks", |resp| resp.checks)
        .into_parts();
    if args.required {
        checks.retain(|check| check.required == Some(true));
        if let Some(rows) = raw.as_array_mut() {
            rows.retain(|row| row["required"] == true);
        }
    }
    if checks.is_empty() {
        let which = if args.required { "required " } else { "" };
        return Err(format!("no {which}checks reported on pull request #{number}").into());
    }
    output::emit(json || args.json, &raw, || {
        print!("{}", render_checks(&checks));
        if args.log_failed {
            print!("{}", render_logs(&checks));
        }
    });
    match checks_exit(&checks) {
        0 => Ok(()),
        code => Err(CommandExit(code).into()),
    }
}

fn render_checks(checks: &[PullRequestCheckResponse]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for check in checks {
        let _ = writeln!(
            out,
            "{}\t{}\t\t{}\t{}",
            check.name,
            check.bucket,
            check.link.as_deref().unwrap_or(""),
            check.description.as_deref().unwrap_or(""),
        );
    }
    out
}

/// Each failed check's log, or why there is none, under a heading naming it.
fn render_logs(checks: &[PullRequestCheckResponse]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for check in checks.iter().filter(|check| check.bucket == "fail") {
        let _ = writeln!(out, "\n=== {} ===", check.name);
        match (&check.log, &check.log_error) {
            (Some(log), _) => {
                out.push_str(log);
                if !log.ends_with('\n') {
                    out.push('\n');
                }
            }
            (None, Some(error)) => {
                let _ = writeln!(out, "(no log: {error})");
            }
            (None, None) => out.push_str("(no log)\n"),
        }
    }
    out
}

/// `gh pr checks`' exit status: a failure outranks a pending check.
fn checks_exit(checks: &[PullRequestCheckResponse]) -> i32 {
    if checks.iter().any(|check| check.bucket == "fail") {
        1
    } else if checks.iter().any(|check| check.bucket == "pending") {
        8
    } else {
        0
    }
}

async fn edit(
    client: &MoatClient,
    cfg: &Config,
    forge: &ForgeRepo,
    args: EditArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let req = EditPullRequestRequest {
        title: args.title,
        body: read_body(args.body, args.body_file.as_deref())?,
        base: args.base,
        task_id: task_id(cfg, args.task),
    };
    let pr = client
        .api()
        .edit_pull_request(&forge.repository_id, args.number, &req)
        .await
        .map_err(|e| failed(forge, e))?;
    output::emit(json || args.json, &pr, || println!("{}", pr.html_url));
    Ok(())
}

async fn list(
    client: &MoatClient,
    cfg: &Config,
    forge: &ForgeRepo,
    args: ListArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let head = match args.head {
        Some(head) => head,
        None => current_git_branch()?,
    };
    let open = open_for_head(client, forge, &head, task_id(cfg, args.task)).await?;
    output::emit(json || args.json, &open, || {
        for pr in open.iter() {
            println!("#{}\t{}\t{}", pr.number, pr.title, pr.html_url);
        }
    });
    Ok(())
}

/// The open pull request from the current branch.
async fn current_number(
    client: &MoatClient,
    forge: &ForgeRepo,
    task_id: Option<String>,
) -> Result<u64, Box<dyn std::error::Error>> {
    let head = current_git_branch()?;
    open_for_head(client, forge, &head, task_id)
        .await?
        .first()
        .map(|pr| pr.number)
        .ok_or_else(|| format!("no open pull request for branch `{head}`").into())
}

async fn open_for_head(
    client: &MoatClient,
    forge: &ForgeRepo,
    head: &str,
    task_id: Option<String>,
) -> Result<WithRaw<Vec<PullRequestResponse>>, Box<dyn std::error::Error>> {
    client
        .api()
        .list_pull_requests(
            &forge.repository_id,
            &ListPullRequestsQuery {
                head: head.to_string(),
                task_id,
            },
        )
        .await
        .map_err(|e| failed(forge, e))
}

fn failed(forge: &ForgeRepo, e: impl std::fmt::Display) -> Box<dyn std::error::Error> {
    format!(
        "{e}\nThis call addressed {}/{} on {}, the repository behind the `origin` remote.",
        forge.owner, forge.name, forge.provider
    )
    .into()
}

fn render(pr: &PullRequestResponse) -> String {
    let draft = if pr.draft { " (draft)" } else { "" };
    let author = pr.author.as_deref().unwrap_or("unknown");
    format!(
        "{title} #{number}\n{state}{draft} • {author} wants to merge {head} into {base}\n{url}\n\n{body}\n",
        title = pr.title,
        number = pr.number,
        state = pr.state,
        head = pr.head,
        base = pr.base,
        url = pr.html_url,
        body = pr.body.as_deref().unwrap_or(""),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rest(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn only_a_github_read_the_wrapped_route_answers_leaves_gh() {
        assert!(serves_github_read("view", &rest("7")));
        assert!(!serves_github_read("view", &rest("")));
        assert!(serves_github_read("list", &rest("--head fix")));
        assert!(serves_github_read("list", &rest("-H fix --json")));
        assert!(!serves_github_read("list", &rest("")));
        assert!(!serves_github_read("view", &rest("7 --comments")));
        assert!(!serves_github_read("view", &rest("7 --json title")));
        assert!(!serves_github_read(
            "view",
            &rest("https://github.com/acme/api/pull/7")
        ));
        assert!(!serves_github_read("view", &rest("--web")));
        assert!(!serves_github_read("comment", &rest("7 --body x")));
    }

    fn check(name: &str, bucket: &str) -> PullRequestCheckResponse {
        PullRequestCheckResponse {
            name: name.into(),
            bucket: bucket.into(),
            description: Some("Failing after 3s".into()),
            link: Some("https://git.example.com/acme/api/actions/runs/622/jobs/0".into()),
            required: Some(true),
            log: None,
            log_error: None,
        }
    }

    #[test]
    fn failed_logs_print_under_their_check_and_say_why_one_is_missing() {
        let mut read = check("validate", "fail");
        read.log = Some("Error: config invalid".into());
        let mut unread = check("lint", "fail");
        unread.log_error = Some("Forgejo has no log for this job".into());
        assert_eq!(
            render_logs(&[read, unread, check("build", "pass")]),
            "\n=== validate ===\nError: config invalid\n\n=== lint ===\n(no log: Forgejo has no log for this job)\n"
        );
    }

    #[test]
    fn checks_print_and_exit_as_gh_pr_checks_does_off_a_terminal() {
        let failing = [
            check("ci / validate (pull_request)", "fail"),
            check("lint", "pending"),
        ];
        assert_eq!(
            render_checks(&failing[..1]),
            "ci / validate (pull_request)\tfail\t\thttps://git.example.com/acme/api/actions/runs/622/jobs/0\tFailing after 3s\n"
        );
        assert_eq!(checks_exit(&failing), 1);
        assert_eq!(checks_exit(&failing[1..]), 8);
        assert_eq!(checks_exit(&[check("lint", "pass")]), 0);
    }

    #[test]
    fn a_view_names_the_pull_request_its_branches_and_url() {
        let rendered = render(&PullRequestResponse {
            provider: "forgejo".into(),
            number: 7,
            title: "Fix it".into(),
            body: Some("Body".into()),
            state: "open".into(),
            draft: false,
            html_url: "https://git.example.com/acme/api/pulls/7".into(),
            head: "fix".into(),
            base: "main".into(),
            author: Some("ada".into()),
        });
        assert!(rendered.starts_with("Fix it #7\nopen • ada wants to merge fix into main\n"));
        assert!(rendered.contains("https://git.example.com/acme/api/pulls/7"));
    }
}
