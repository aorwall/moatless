//! Loop commands.
//!
//! A loop is the standing definition of recurring agent work, fired by a
//! subscription (adapter events) or a schedule (cron).

use clap::Subcommand;
use moatless_api_schemas::enums::AdapterKind;
use moatless_api_schemas::loops::{
    Loop, LoopConfigSource, LoopExecutionState, LoopKind, LoopRecentTaskItem, RunLoopRequest,
};

use super::adapters::parse_adapter_kind;
use crate::client::{ClientError, MoatClient};
use crate::output;

#[derive(Subcommand)]
pub enum LoopsAction {
    /// List loops
    List {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        adapter: Option<String>,
    },
    /// List the tasks a loop most recently spawned, newest first
    Tasks {
        #[arg(long)]
        id: String,
        /// Max rows, default 10, capped at 50 by the server
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Fire a loop now, as its schedule would: a Task with the loop's
    /// workspace, run-as user and prompt, whose `--scope loop` memory is the
    /// loop's. Administrators only; the loop needs a run-as user, which the
    /// Helm `loops` list gives it
    Run {
        #[arg(long)]
        id: String,
        /// First message. Defaults to a schedule loop's message template;
        /// required for any other loop
        #[arg(long)]
        message: Option<String>,
    },
}

pub async fn run_loops(
    client: &MoatClient,
    action: LoopsAction,
    json: bool,
) -> Result<(), ClientError> {
    match action {
        LoopsAction::List { kind, adapter } => {
            let kind = kind.as_deref().map(parse_loop_kind).transpose()?;
            let adapter = adapter.as_deref().map(parse_adapter_kind).transpose()?;
            let items = client
                .api()
                .list_loops(kind.map(LoopKind::as_str), adapter.map(AdapterKind::as_str))
                .await?;
            output::emit(json, &items, || format_loop_list(&items));
        }
        LoopsAction::Tasks { id, limit } => {
            let items = client.api().list_loop_recent_tasks(&id, limit).await?;
            output::emit(json, &items, || format_loop_task_list(&items));
        }
        LoopsAction::Run { id, message } => {
            let fired = client
                .api()
                .run_loop(&id, &RunLoopRequest { message })
                .await?;
            output::emit(json, &fired, || println!("{}", fired.task_id));
        }
    }
    Ok(())
}

fn parse_loop_kind(value: &str) -> Result<LoopKind, ClientError> {
    LoopKind::try_from(value).map_err(ClientError::Other)
}

/// Why a row is or is not running.
///
/// `active` alone collapses two states with different fixes: the Helm `loops`
/// list never named this Loop, or it named it and the Loop has no run-as user.
fn state_cell(l: &Loop) -> &'static str {
    match l.execution_state {
        LoopExecutionState::Active => "active",
        LoopExecutionState::Paused => "paused",
        LoopExecutionState::AwaitingApproval => "awaiting-approval",
    }
}

fn config_source_cell(l: &Loop) -> &'static str {
    match l.config_source {
        LoopConfigSource::Git => "git",
        LoopConfigSource::Manual => "manual",
    }
}

fn format_loop_list(loops: &[Loop]) {
    let rows: Vec<Vec<String>> = loops
        .iter()
        .map(|l| {
            vec![
                l.id.clone(),
                l.name.clone(),
                l.kind.as_str().to_string(),
                state_cell(l).to_string(),
                config_source_cell(l).to_string(),
            ]
        })
        .collect();
    output::print_table(&["ID", "NAME", "KIND", "STATE", "CONFIG"], &rows);
}

/// The return channel a spawned task answers on, or `-` when it has none —
/// see [`LoopRecentTaskItem::binding`]. `-` is a task nothing routes back, not
/// a task with an unnamed channel.
fn binding_cell(item: &LoopRecentTaskItem) -> String {
    item.binding.as_ref().map_or_else(
        || "-".to_string(),
        |b| format!("{}:{}", b.adapter_kind.as_str(), b.subject_key),
    )
}

fn format_loop_task_list(items: &[LoopRecentTaskItem]) {
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            vec![
                item.task.task_id.clone(),
                item.task.status.as_str().to_string(),
                item.task.created_at.clone(),
                binding_cell(item),
                item.task.title.clone(),
            ]
        })
        .collect();
    output::print_table(&["TASK ID", "STATUS", "CREATED", "BINDING", "TITLE"], &rows);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absent binding renders `-`, and must not fail to parse: the field is
    /// `null` on the wire, not omitted.
    #[test]
    fn a_task_with_no_binding_names_no_channel() {
        let items: Vec<LoopRecentTaskItem> = serde_json::from_value(serde_json::json!([
            {
                "task": {
                    "taskId": "t-1", "shortId": "t1", "title": "Review PR",
                    "status": "open", "createdAt": "2026-09-18T06:05:07Z"
                },
                "binding": {
                    "id": "b-1", "taskId": "t-1", "adapterKind": "pull_request",
                    "connectionId": "c-1", "loopId": "l-1", "subjectKind": "pull_request",
                    "subjectKey": "soaplabs/moatless#959", "destinationConfig": {},
                    "metadata": {}, "lastExternalEventId": null, "origin": "adapter_event",
                    "createdAt": "2026-09-18T06:00:00Z", "lastEventAt": "2026-09-18T06:05:00Z"
                }
            },
            {
                "task": {
                    "taskId": "t-2", "shortId": null, "title": "Nightly sweep",
                    "status": "closed", "createdAt": "2026-09-17T02:00:00Z"
                },
                "binding": null
            }
        ]))
        .expect("the wire shape the CLI reads");
        assert_eq!(
            binding_cell(&items[0]),
            "pull_request:soaplabs/moatless#959"
        );
        assert_eq!(binding_cell(&items[1]), "-");
    }
}
