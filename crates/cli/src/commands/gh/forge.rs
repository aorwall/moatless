//! `moat pr` against a repository GitHub does not host, through the backend's
//! `/api/v1/repositories/{id}/pull-requests`, which writes as the task's
//! run-as user so no token reaches the pod.

use clap::Parser;
use moatless_api_schemas::pull_requests::{
    CreatePullRequestRequest, EditPullRequestRequest, ListPullRequestsQuery,
    PullRequestCommentRequest, PullRequestResponse, ViewPullRequestQuery,
};

use super::repo::{ForgeRepo, current_git_branch};
use super::typed::{CommentArgs, PrCreateArgs, read_body, required_body, with_argv0};
use crate::client::MoatClient;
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
             it serves create, comment, view, edit and list",
            forge.provider
        )
        .into()),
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
    let number = if let Some(number) = args.number {
        number
    } else {
        let head = current_git_branch()?;
        open_for_head(client, forge, &head, task_id.clone())
            .await?
            .first()
            .map(|pr| pr.number)
            .ok_or_else(|| format!("no open pull request for branch `{head}`"))?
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
        for pr in &open {
            println!("#{}\t{}\t{}", pr.number, pr.title, pr.html_url);
        }
    });
    Ok(())
}

async fn open_for_head(
    client: &MoatClient,
    forge: &ForgeRepo,
    head: &str,
    task_id: Option<String>,
) -> Result<Vec<PullRequestResponse>, Box<dyn std::error::Error>> {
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
