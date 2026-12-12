//! The Block Kit message an Action request is posted as. Every piece of
//! request data is escaped, so a reason or an input cannot mention anyone,
//! link anywhere, or leave the code block it is shown in.

use std::fmt::Write as _;

use moatless_types::action_notice::{ActionNotice, NoticeState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const APPROVE: &str = "moatless_action_approve";
pub(crate) const DECLINE: &str = "moatless_action_decline";

/// Slack's limit on a section's text.
const SECTION_CHARS: usize = 3000;
/// Slack allows 50 blocks; the rest are the card's own.
const MAX_SHOWN_BLOCKS: usize = 40;

/// What a button carries back: the request and the hash of what it shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ButtonValue {
    #[serde(rename = "t")]
    pub task_id: String,
    #[serde(rename = "r")]
    pub request_id: String,
    #[serde(rename = "h")]
    pub hash: String,
}

/// A rendered card: the notification text and the blocks.
pub(crate) struct Card {
    pub text: String,
    pub blocks: Vec<Value>,
}

/// Escape `&`, `<` and `>`, which is all Slack's mrkdwn parses links,
/// mentions and `<!channel>` from.
pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Render `notice`. Its buttons show only while it is pending and every
/// input and the whole dry run fit on the card: an approver is never asked to
/// approve what the card does not show.
pub(crate) fn render(notice: &ActionNotice, task_url: Option<&str>) -> Card {
    let title = escape(&notice.title);
    let mut head = format!("*Action request:* {title} (`{}`)", escape(&notice.action));
    if !notice.description.trim().is_empty() {
        head.push('\n');
        head.push_str(&escape(&notice.description));
    }
    head.push_str("\nRequested by task ");
    match task_url {
        Some(url) => {
            // reason: writing to a `String` cannot fail.
            let _ = write!(
                head,
                "<{}|{}>",
                escape(url),
                escape(&notice.requester_task_id)
            );
        }
        None => {
            // reason: writing to a `String` cannot fail.
            let _ = write!(head, "`{}`", escape(&notice.requester_task_id));
        }
    }
    let mut blocks = vec![section(&head)];

    let mut shown = code_sections("*Inputs*", &pretty(&notice.inputs));
    match &notice.preview {
        Some(preview) => shown.extend(code_sections("*Dry run*", &pretty(preview))),
        None => shown.push(section("*Dry run*: none; this Action makes no dry run.")),
    }
    if !notice.reason.trim().is_empty() {
        shown.extend(code_sections(
            "*Reason*, in the agent's own words (not checked)",
            &notice.reason,
        ));
    }
    let fits = shown.len() <= MAX_SHOWN_BLOCKS;
    if fits {
        blocks.extend(shown);
    } else {
        blocks.push(section(
            "The inputs and dry run are too long to show here, so this request can \
             only be answered in its task.",
        ));
    }
    blocks.push(json!({
        "type": "context",
        "elements": [{ "type": "mrkdwn", "text": format!(
            "Approvers: `{}` · expires <!date^{}^{{date_short_pretty}} {{time}}|{}> · `{}`",
            escape(&notice.approver_group),
            notice.expires_at.timestamp(),
            notice.expires_at.to_rfc3339(),
            escape(&notice.approval_hash),
        ) }],
    }));
    match &notice.state {
        NoticeState::Pending if fits => blocks.push(buttons(notice)),
        NoticeState::Pending => {}
        state => blocks.push(section(&outcome(state))),
    }
    Card {
        text: format!("Action request: {title}"),
        blocks,
    }
}

fn buttons(notice: &ActionNotice) -> Value {
    let value = serde_json::to_string(&ButtonValue {
        task_id: notice.requester_task_id.clone(),
        request_id: notice.request_id.clone(),
        hash: notice.approval_hash.clone(),
    })
    .unwrap_or_default();
    let title = escape(&notice.title);
    json!({
        "type": "actions",
        "block_id": "moatless_action_answer",
        "elements": [
            {
                "type": "button",
                "action_id": APPROVE,
                "style": "primary",
                "text": { "type": "plain_text", "text": "Approve" },
                "value": value,
                "confirm": {
                    "title": { "type": "plain_text", "text": "Run this Action?" },
                    "text": { "type": "mrkdwn", "text": format!(
                        "Run *{title}* with the inputs and dry run shown above, as you."
                    ) },
                    "confirm": { "type": "plain_text", "text": "Approve and run" },
                    "deny": { "type": "plain_text", "text": "Cancel" },
                    "style": "danger",
                },
            },
            {
                "type": "button",
                "action_id": DECLINE,
                "text": { "type": "plain_text", "text": "Decline" },
                "value": value,
            },
        ],
    })
}

fn outcome(state: &NoticeState) -> String {
    match state {
        NoticeState::Pending => String::new(),
        NoticeState::Declined { by } => format!(":no_entry: Declined by *{}*.", escape(by)),
        NoticeState::Expired => ":hourglass: Expired: nobody answered in time.".to_string(),
        NoticeState::Running { by } => format!(":gear: Approved by *{}*; running.", escape(by)),
        NoticeState::Succeeded { by } => {
            format!(
                ":white_check_mark: Approved by *{}*; succeeded.",
                escape(by)
            )
        }
        NoticeState::Failed { by, error } => {
            let mut text = format!(":x: Approved by *{}*; failed.", escape(by));
            if let Some(error) = error {
                // reason: writing to a `String` cannot fail.
                let _ = write!(text, "\n```{}```", fenced(error));
            }
            truncate(&text, SECTION_CHARS)
        }
    }
}

fn section(text: &str) -> Value {
    json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } })
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// `text` escaped, with a zero-width space after each backtick so no run of
/// three can close the fence it is shown in. Displays as the same text.
fn fenced(text: &str) -> String {
    escape(text).replace('`', "`\u{200B}")
}

/// `text` in code blocks under `label`, split across as many sections as
/// Slack's length limit needs and none of it dropped.
fn code_sections(label: &str, text: &str) -> Vec<Value> {
    let room = SECTION_CHARS - label.chars().count() - 8;
    let mut chunks = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let piece = fenced(c.encode_utf8(&mut [0; 4]));
        let width = piece.chars().count();
        if used + width > room {
            chunks.push(String::new());
            used = 0;
        }
        if let Some(chunk) = chunks.last_mut() {
            chunk.push_str(&piece);
        }
        used += width;
    }
    chunks
        .iter()
        .enumerate()
        .map(|(i, chunk)| {
            let label = if i == 0 { label } else { "" };
            section(&format!("{label}\n```{chunk}```"))
        })
        .collect()
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max - 4).collect();
    cut.push_str("…```");
    cut
}

#[cfg(test)]
#[path = "approval_card_tests.rs"]
pub(crate) mod tests;
