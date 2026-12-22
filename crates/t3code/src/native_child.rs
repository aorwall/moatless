//! `orchestration.getNativeChildWork`: what a subagent the provider ran itself
//! did, read from the Messages and activities under the call that spawned it.

use std::collections::VecDeque;

use moatless_tasks::conversation::transcript::SubagentTranscript;
use moatless_types::access_control::ScopeContext;
use moatless_types::activity::{Activity, ActivityKind, ActivityStatus, ActivityView, result_text};
use serde_json::{Value, json};

use crate::activity::is_subagent_call;
use crate::reads::T3Reads;

/// The newest rows read of each kind, per subagent.
const STEP_LIMIT: usize = 200;
/// How many subagents one answer holds: the named one, then those it spawned.
const CHILD_LIMIT: usize = 20;
/// The most characters of one step's text or tool input.
const STEP_TEXT_LIMIT: usize = 4_000;

/// The `subagentId` a provider-native subagent's turn item carries.
pub(crate) fn subagent_id(activity_id: &str) -> String {
    format!("{activity_id}:subagent")
}

/// The Task and activity a native child's thread id names: the parent
/// thread's id, `:`, then the item's [`subagent_id`]. The client builds it, as
/// a provider-native subagent has no thread of its own here.
fn spawning_call(thread_id: &str) -> Option<(&str, &str)> {
    let (task_id, activity_id) = thread_id.strip_suffix(":subagent")?.rsplit_once(':')?;
    (!task_id.is_empty() && uuid::Uuid::try_parse(activity_id).is_ok())
        .then_some((task_id, activity_id))
}

/// The subagent `thread_id` names and the ones it spawned, or no children when
/// the viewer may not read the Task, or it made no such call.
pub(crate) async fn native_child_work(
    reads: &T3Reads,
    viewer: &ScopeContext,
    thread_id: &str,
) -> Result<Value, sqlx::Error> {
    let none = json!({ "children": [] });
    let Some((task_id, activity_id)) = spawning_call(thread_id) else {
        return Ok(none);
    };
    let conversations = reads.conversations();
    if !conversations.can_read_conversation(viewer, task_id).await? {
        return Ok(none);
    }
    let call = conversations.activity(task_id, activity_id).await?;
    let mut waiting: VecDeque<Activity> = call.into_iter().filter(spawned).collect();
    let mut children = Vec::new();
    while let Some(call) = waiting.pop_front() {
        let Some(tool_use_id) = call.tool_use_id.as_deref() else {
            continue;
        };
        let mut work = conversations
            .subagent_transcript(task_id, tool_use_id, STEP_LIMIT)
            .await?;
        children.push(child(&call, tool_use_id, &work));
        work.activities.retain(spawned);
        let room = CHILD_LIMIT.saturating_sub(children.len() + waiting.len());
        waiting.extend(work.activities.into_iter().take(room));
    }
    Ok(json!({ "children": children }))
}

fn spawned(activity: &Activity) -> bool {
    is_subagent_call(&ActivityView::new(activity))
}

/// One `OrchestrationV2NativeChildWork`. `steps` is `null` while the provider
/// has reported none, which the client shows as "No transcript yet".
fn child(call: &Activity, tool_use_id: &str, work: &SubagentTranscript) -> Value {
    let input = call.tool_input();
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| input.get(*key)?.as_str())
            .unwrap_or_default()
    };
    let steps = steps(work);
    json!({
        "conversationId": tool_use_id,
        "role": text(&["subagent_type", "description"]),
        "prompt": text(&["prompt", "description"]),
        "steps": if steps.is_empty() { Value::Null } else { json!(steps) },
        "truncated": work.truncated,
    })
}

fn steps(work: &SubagentTranscript) -> Vec<Value> {
    let mut placed: Vec<((i64, i32), Value)> = work
        .messages
        .iter()
        // Before the calls the same reply made, which share its position.
        .map(|message| {
            (
                (message.position, -1),
                step("message", None, Some(&message.text), &[]),
            )
        })
        .chain(work.activities.iter().filter_map(|activity| {
            Some((
                (activity.position, activity.ordinal),
                activity_step(activity)?,
            ))
        }))
        .collect();
    placed.sort_by_key(|(place, _)| *place);
    placed
        .into_iter()
        .enumerate()
        .map(|(index, (_, mut step))| {
            step["index"] = json!(index);
            step
        })
        .collect()
}

fn activity_step(activity: &Activity) -> Option<Value> {
    match activity.kind {
        ActivityKind::Thinking => {
            let text = activity.payload.get("text").and_then(Value::as_str);
            text.filter(|text| !text.is_empty())
                .map(|text| step("thinking", None, Some(text), &[]))
        }
        ActivityKind::ToolCall => {
            // `DONE` is the one status the client leaves unsaid.
            let status = match activity.status {
                ActivityStatus::InProgress => "RUNNING",
                ActivityStatus::Completed => "DONE",
                ActivityStatus::Failed => "FAILED",
            };
            let call = json!({
                "name": activity.summary,
                "input": clipped(&activity.tool_input().to_string()),
            });
            let output = activity.result().and_then(result_text);
            Some(step("tool_call", Some(status), output, &[call]))
        }
        _ => None,
    }
}

fn step(kind: &str, status: Option<&str>, text: Option<&str>, calls: &[Value]) -> Value {
    json!({
        "type": kind,
        "status": status,
        "text": text.map(clipped),
        "toolCalls": calls,
    })
}

fn clipped(text: &str) -> String {
    match text.char_indices().nth(STEP_TEXT_LIMIT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIVITY: &str = "11111111-1111-1111-1111-111111111111";

    #[test]
    fn a_thread_id_names_the_call_that_spawned_the_child() {
        let thread_id = format!("task-1:{}", subagent_id(ACTIVITY));
        assert_eq!(spawning_call(&thread_id), Some(("task-1", ACTIVITY)));
        for other in ["task-1", ACTIVITY, "task-1:x:subagent", ":x:subagent"] {
            assert_eq!(spawning_call(other), None, "{other}");
        }
    }

    #[test]
    fn a_long_step_is_cut_between_characters() {
        let text = "é".repeat(STEP_TEXT_LIMIT + 1);
        assert_eq!(clipped(&text).chars().count(), STEP_TEXT_LIMIT + 1);
        assert_eq!(clipped("short"), "short");
    }
}
