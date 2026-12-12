//! Task requests, held answers and Action requests as T3's approval cards.
//!
//! The server answers both, not a running agent, so neither expires with its
//! turn: a card waits until its answering row exists. `commands::approval_respond`
//! tells them from a parked call's by the prefixes below.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::scalar::instant;
use super::transcript::activity_anchor;
use super::v2_items::layered;
use super::v2_provider::provider_session_id;
use crate::dao::Conversation;
use crate::transcript::Transcript;
use moatless_tasks::action::spec::approval_hash;
use moatless_types::activity::{
    ActionAnswered, ActionOutcome, ActionRequested, ActionSlackPost, Activity, ActivityKind,
    AnswerHeld, AnswerReleaseOutcome, AnswerReleased, TaskRequestAnswered, TaskRequestOutcome,
    TaskRequested,
};

/// The `requestId` prefix of a task request's card.
pub(crate) const TASK_REQUEST_PREFIX: &str = "task-request:";
/// The `requestId` prefix of a held answer's card.
pub(crate) const HELD_ANSWER_PREFIX: &str = "held-answer:";
/// The `requestId` prefix of an Action request's card.
pub(crate) const ACTION_REQUEST_PREFIX: &str = "action-request:";

/// One card: what it asks, and the decision it was answered with, if any.
struct Card {
    request_id: String,
    prompt: String,
    reason: Option<String>,
    options: Value,
    answered: Option<(&'static str, DateTime<Utc>)>,
}

fn task_request_card(transcript: &Transcript, activity: &Activity) -> Option<Card> {
    let asked: TaskRequested = serde_json::from_value(activity.payload.clone()).ok()?;
    let answered = answer_of::<TaskRequestAnswered>(
        transcript,
        ActivityKind::TaskRequestAnswered,
        |answered| answered.request_id == asked.request_id,
    )
    .map(|(answered, at)| {
        let decision = match answered.outcome {
            TaskRequestOutcome::Approved => "accept",
            TaskRequestOutcome::Declined => "decline",
        };
        (decision, at)
    });
    Some(Card {
        request_id: format!("{TASK_REQUEST_PREFIX}{}", asked.request_id),
        prompt: format!(
            "Start a task in {} as you, with this message:\n\n{}",
            asked.workspace, asked.message
        ),
        reason: Some(asked.reason).filter(|reason| !reason.trim().is_empty()),
        options: json!([
            { "decision": "accept", "label": "Approve and start the task" },
            { "decision": "decline", "label": "Decline" },
        ]),
        answered,
    })
}

fn held_answer_card(transcript: &Transcript, activity: &Activity) -> Option<Card> {
    let held: AnswerHeld = serde_json::from_value(activity.payload.clone()).ok()?;
    let answered =
        answer_of::<AnswerReleased>(transcript, ActivityKind::AnswerReleased, |decided| {
            decided.answer_id == held.answer_id
        })
        .map(|(decided, at)| {
            let decision = match (decided.outcome, decided.link_ended) {
                (AnswerReleaseOutcome::Released, _) => "accept",
                (AnswerReleaseOutcome::Withheld, false) => "decline",
                (AnswerReleaseOutcome::Withheld, true) => "cancel",
            };
            (decision, at)
        });
    Some(Card {
        request_id: format!("{HELD_ANSWER_PREFIX}{}", held.answer_id),
        prompt: format!(
            "Send this task's answer to turn {} to task {}, which requested it?",
            held.turn_number, held.requester_task_id
        ),
        reason: None,
        options: json!([
            { "decision": "accept", "label": "Send to the requesting task" },
            { "decision": "decline", "label": "Withhold" },
            { "decision": "cancel", "label": "Withhold and end the link" },
        ]),
        answered,
    })
}

fn action_request_card(transcript: &Transcript, activity: &Activity) -> Option<Card> {
    let asked: ActionRequested = serde_json::from_value(activity.payload.clone()).ok()?;
    let answered =
        answer_of::<ActionAnswered>(transcript, ActivityKind::ActionAnswered, |answered| {
            answered.request_id == asked.request_id
        })
        .map(|(answered, at)| {
            let decision = match answered.outcome {
                ActionOutcome::Approved => "accept",
                ActionOutcome::Declined => "decline",
                ActionOutcome::Expired => "cancel",
            };
            (decision, at)
        });
    let pretty = |value: &Value| serde_json::to_string_pretty(value).unwrap_or_default();
    let dry_run = asked
        .preview
        .as_ref()
        .map_or_default(|preview| format!("\n\nDry run:\n{}", pretty(preview)));
    // Recomputed from what this card shows rather than read from the payload,
    // and carried in the request id, so an approval names what it saw.
    let shown_hash = approval_hash(&asked.inputs, asked.preview.as_ref());
    // Intent, not result: `slack` is decided before the post is tried, so a
    // failed post must not leave the card claiming one.
    let slack = match asked.slack {
        None => String::new(),
        Some(ActionSlackPost::InThread) => "\n\nAlso sent for an answer to this task's Slack \
             thread; if it is not there, answer it here."
            .to_string(),
        Some(ActionSlackPost::InChannel) => "\n\nAlso sent for an answer to this task's Slack \
             channel; if it is not there, answer it here."
            .to_string(),
        Some(ActionSlackPost::NotPosted) => format!(
            "\n\nNot sent to Slack: this task is bound to no Slack thread in a channel `{}` \
             posts approvals to. Answer it here.",
            asked.action
        ),
        Some(ActionSlackPost::Unresolved) => "\n\nNot sent to Slack: this task's Slack \
             thread could not be looked up. Answer it here."
            .to_string(),
    };
    let prompt = format!(
        "Run the Action `{}`: {}\n\n{}\n\nInputs:\n{}{dry_run}\n\n\
         Only a member of `{}` may answer. Approving binds the run to {}. \
         Unanswered, it expires at {}.{slack}",
        asked.action,
        asked.title,
        asked.description,
        pretty(&asked.inputs),
        asked.approver_group,
        shown_hash,
        instant(asked.expires_at),
    );
    Some(Card {
        request_id: format!("{ACTION_REQUEST_PREFIX}{}:{shown_hash}", asked.request_id),
        prompt,
        reason: Some(asked.reason).filter(|reason| !reason.trim().is_empty()),
        options: json!([
            { "decision": "accept", "label": "Approve and run" },
            { "decision": "decline", "label": "Decline" },
        ]),
        answered,
    })
}

/// The answering row's payload, and when it was answered.
fn answer_of<T: serde::de::DeserializeOwned>(
    transcript: &Transcript,
    kind: ActivityKind,
    matches: impl Fn(&T) -> bool,
) -> Option<(T, DateTime<Utc>)> {
    transcript
        .activities
        .iter()
        .filter(|row| row.kind == kind)
        .filter_map(|row| {
            let answer = serde_json::from_value::<T>(row.payload.clone()).ok()?;
            Some((answer, row.created_at))
        })
        .find(|(answer, _)| matches(answer))
}

fn card(transcript: &Transcript, activity: &Activity) -> Option<Card> {
    match activity.kind {
        ActivityKind::TaskRequested => task_request_card(transcript, activity),
        ActivityKind::AnswerHeld => held_answer_card(transcript, activity),
        ActivityKind::ActionRequested => action_request_card(transcript, activity),
        _ => None,
    }
}

/// The `approval_request` turn item for a `TaskRequested`, `AnswerHeld` or
/// `ActionRequested` row; `None` for any other.
pub(super) fn task_request_item(
    transcript: &Transcript,
    activity: &Activity,
    base: Value,
) -> Option<Value> {
    let card = card(transcript, activity)?;
    let mut fields = json!({
        "type": "approval_request",
        "requestId": card.request_id,
        "requestKind": "permission",
        "prompt": card.prompt,
        "options": card.options,
    });
    if let Some(reason) = card.reason {
        fields["reason"] = json!(reason);
    }
    let mut item = layered(base, fields);
    item["status"] = json!(if card.answered.is_some() {
        "completed"
    } else {
        "waiting"
    });
    Some(item)
}

/// The runtime requests of the Thread's task request and held answer cards.
pub(super) fn task_request_runtime_requests<'a>(
    conversation: &'a Conversation,
    transcript: &'a Transcript,
) -> impl Iterator<Item = Value> + 'a {
    transcript.activities.iter().filter_map(move |activity| {
        let card = card(transcript, activity)?;
        let (_, at) = activity_anchor(conversation, transcript, activity);
        let mut row = json!({
            "id": card.request_id,
            "nodeId": format!("node:{}", card.request_id),
            "providerTurnId": Value::Null,
            "nativeRequestRef": Value::Null,
            "kind": "permission",
            "status": "pending",
            "responseCapability": {
                "type": "live",
                "providerSessionId": provider_session_id(&conversation.task_id),
                "supportsFeedback": false
            },
            "createdAt": at,
            "resolvedAt": Value::Null
        });
        if let Some((decision, resolved_at)) = card.answered {
            row["status"] = json!("resolved");
            row["resolvedAt"] = json!(instant(resolved_at));
            row["decision"] = json!(decision);
        }
        Some(row)
    })
}
