//! Unified `moat send` command — drives a task, DMs a user, or
//! pass-through-sends through any adapter destination. Replies to specific
//! inbound messages live under `moat messages reply --message <id>`.

use std::time::Duration;

use clap::{ArgGroup, Args};
use moatless_api_client::{ApiError, WithRaw};
use moatless_api_schemas::adapters::AdapterSendRequest;
use moatless_api_schemas::enums::AdapterKind;
use moatless_api_schemas::message::{
    MESSAGE_ALREADY_SENT, SendMessageRequest, SendMessageResponse,
};
use moatless_api_schemas::user::SendDmRequest;
use moatless_types::agent::AgentMode;

use crate::client::MoatClient;
use crate::commands::input::{read_json_arg, read_text_or_stdin, upload_files};
use crate::config::Config;
use crate::output;

#[derive(Args)]
#[command(group(
    ArgGroup::new("send_target")
        .required(true)
        .args(["task", "user", "to"])
))]
pub struct SendArgs {
    /// Drive the agent on a task by ID.
    ///
    /// The recipient is an AI agent, not a person: send one message per
    /// completed unit of work, covering only the outcome and what to act on —
    /// no acknowledgements or progress updates.
    #[arg(long, group = "send_target")]
    pub task: Option<String>,

    /// DM a moatless user by login
    #[arg(long, group = "send_target")]
    pub user: Option<String>,

    /// Generic adapter pass-through: adapter-specific destination string (e.g.
    /// `channel:C123`, `dm:D456`, `thread:C123/172...`, `issue:LIN-12`). Pair
    /// with `--via`.
    #[arg(long, group = "send_target", requires = "via")]
    pub to: Option<String>,

    /// Adapter-native rich payload, inline JSON or `@file`, naming the adapter
    /// it addresses: `{"kind":"slack","blocks":[...]}`. `--text` is still sent.
    ///
    /// Requires `--to` — the only send request that carries a presentation, so
    /// DM rich blocks to the person's `dm:<id>`.
    #[arg(long, requires = "to")]
    pub rich: Option<String>,

    /// Adapter selector. For `--user`: provider ID type to look up (slack). For `--to`: adapter kind to dispatch through.
    #[arg(long)]
    pub via: Option<String>,

    /// Explicit connection ID for `--to`. Auto-resolves if there's only one.
    #[arg(long, requires = "to")]
    pub connection: Option<String>,

    /// Message text. Reads from stdin if omitted and stdin is piped.
    #[arg(long)]
    pub text: Option<String>,

    /// File(s) to attach. Repeatable.
    #[arg(long = "file")]
    pub files: Vec<String>,

    /// Task ID to bind the send to. Defaults to `$TASK_ID` for `--user`/`--to`.
    #[arg(long)]
    pub task_id: Option<String>,

    /// With `--task`: wait for the agent's active turn to end and open the
    /// next one, instead of steering the message into the turn.
    #[arg(long, requires = "task")]
    pub queue: bool,

    /// With `--task`: reasoning effort for the turn this message starts, in
    /// the harness's own vocabulary (`low`/`medium`/`high`/`xhigh`/`max` for
    /// Claude). Effort is per message, not per task: omit it and the turn
    /// runs on the agent's default, whatever an earlier turn used.
    #[arg(long)]
    pub effort: Option<String>,
}

/// How long to wait before each retry of a send that got no answer.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// Post `req`, repeating it when no answer says whether it was queued. Safe
/// because every attempt carries the same `idempotency_key`.
async fn send_to_task(
    moat: &MoatClient,
    task_id: &str,
    req: &SendMessageRequest,
) -> Result<WithRaw<SendMessageResponse>, ApiError> {
    let mut delays = RETRY_DELAYS.into_iter();
    loop {
        match moat.api().send_message(task_id, req).await {
            Err(error) if is_unanswered(&error) => {
                let Some(delay) = delays.next() else {
                    eprintln!(
                        "The message may still have been sent, and sending it again would be a \
                         second message: check `moat messages list {task_id}` first."
                    );
                    return Err(error);
                };
                tokio::time::sleep(delay).await;
            }
            answered => return answered,
        }
    }
}

/// Whether `error` leaves open if the backend took the request.
fn is_unanswered(error: &ApiError) -> bool {
    match error {
        ApiError::Http(_) => true,
        ApiError::Api { status, .. } => matches!(status, 502..=504),
        ApiError::Unauthorized | ApiError::InvalidJson(_) => false,
    }
}

pub async fn run(
    moat: &MoatClient,
    args: SendArgs,
    cfg: &Config,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let text = read_text_or_stdin(args.text, "Pass the message with `--text <text>`")?;
    let file_ids = upload_files(moat, &args.files).await?;
    let task_id_ctx: Option<String> = args
        .task_id
        .clone()
        .or_else(|| cfg.task_id().map(String::from));

    if let Some(id) = args.task {
        if !file_ids.is_empty() {
            return Err("--file is not supported with --task".into());
        }
        let req = SendMessageRequest {
            message: text,
            // The CLI always drives the agent in edit mode; plan mode is a UI affordance.
            agent_mode: Some(AgentMode("edit".to_string())),
            contexts: Vec::new(),
            file_ids: Vec::new(),
            model: None,
            effort: args.effort,
            resume: None,
            tool_name: None,
            tool_response: None,
            tool_use_id: None,
            source_task_id: cfg.task_id().map(std::string::ToString::to_string),
            start_fresh: None,
            skills: Vec::new(),
            queue: args.queue,
            idempotency_key: Some(uuid::Uuid::new_v4().to_string()),
        };
        let resp = send_to_task(moat, &id, &req).await?;
        output::emit(json, &resp, || {
            if resp.status == MESSAGE_ALREADY_SENT {
                println!(
                    "Message sent to task {id} by an earlier attempt; the retry added nothing."
                );
            } else {
                println!("Message sent to task {id}.");
            }
        });
        return Ok(());
    }

    // Checked here rather than with clap's `requires`, which this target
    // group does not enforce.
    if args.effort.is_some() {
        return Err("--effort is only supported with --task".into());
    }

    if let Some(login) = args.user {
        if !file_ids.is_empty() {
            return Err("--file is not supported with --user".into());
        }
        let provider = args.via.clone().unwrap_or_else(|| "slack".to_string());
        let req = SendDmRequest {
            provider,
            text,
            task_id: task_id_ctx.clone(),
        };
        let resp = moat.api().send_user_dm(&login, &req).await?;
        output::emit(json, &resp, || {
            println!(
                "DM sent to {login}. Conversation: {}, ts: {}{}",
                resp.conversation_id,
                resp.message_ts,
                if resp.binding_id.is_empty() {
                    String::new()
                } else {
                    format!(", binding: {}", resp.binding_id)
                }
            );
        });
        return Ok(());
    }

    if let Some(destination) = args.to {
        let via = args.via.as_deref().ok_or("--via is required with --to")?;
        let adapter = AdapterKind::parse(via).ok_or_else(|| format!("Unknown adapter: {via}"))?;
        let presentation = args
            .rich
            .as_deref()
            .map(|arg| read_json_arg("--rich", arg))
            .transpose()?;
        let req = AdapterSendRequest {
            adapter,
            connection_id: args.connection,
            destination,
            text,
            file_ids,
            task_id: task_id_ctx.clone(),
            presentation,
        };
        let resp = moat.api().adapter_send(&req).await?;
        output::emit(json, &resp, || {
            print!("Sent via {} ({}).", via, resp.subject_kind);
            if let Some(binding_id) = &resp.binding_id {
                print!(" Binding: {binding_id}.");
            }
            println!(" External id: {}", resp.external_id);
        });
        return Ok(());
    }

    Err("No target specified. Pass one of --task, --user, --to".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        args: SendArgs,
    }

    fn parse(argv: &[&str]) -> Result<SendArgs, clap::Error> {
        let mut full = vec!["moat"];
        full.extend_from_slice(argv);
        <TestCli as clap::Parser>::try_parse_from(full).map(|cli| cli.args)
    }

    #[test]
    fn effort_reaches_a_task_send() {
        let args = parse(&["--task", "t-1", "--text", "go", "--effort", "low"]).expect("parses");
        assert_eq!(args.effort.as_deref(), Some("low"));
    }
}
