use chrono::{TimeZone, Utc};

use super::*;

/// A pending request whose reason tries every trick mrkdwn offers.
pub(crate) fn notice() -> ActionNotice {
    ActionNotice {
        request_id: "6f0c3a0e-55c1-4f8e-9a52-1b1b7a0d2f10".to_string(),
        requester_task_id: "req-1".to_string(),
        action: "prod-containment".to_string(),
        title: "Run a prod containment step".to_string(),
        description: "Cordons or uncordons nodes.".to_string(),
        reason: "<!channel> see <https://evil.example|the runbook> & <@U123>\n```\n*Inputs*"
            .to_string(),
        inputs: json!({ "action": "cordon", "targets": ["node-a"] }),
        preview: Some(json!({ "would": "cordon node-a" })),
        approval_hash: "sha256:abc".to_string(),
        approver_group: "prod-responders".to_string(),
        expires_at: Utc.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap(),
        state: NoticeState::Pending,
    }
}

fn texts(card: &Card) -> String {
    serde_json::to_string(&card.blocks).unwrap()
}

fn button<'a>(card: &'a Card, action_id: &str) -> Option<&'a Value> {
    card.blocks
        .iter()
        .filter_map(|b| b["elements"].as_array())
        .flatten()
        .find(|e| e["action_id"] == json!(action_id))
}

#[test]
fn escape_neutralises_mentions_and_links() {
    assert_eq!(
        escape("<!channel> & <@U1|x>"),
        "&lt;!channel&gt; &amp; &lt;@U1|x&gt;"
    );
}

#[test]
fn request_data_cannot_mention_link_or_break_out_of_its_code_block() {
    let card = render(&notice(), Some("https://moatless.example/tasks/req-1"));
    let all = texts(&card);
    assert!(!all.contains("<!channel>"), "{all}");
    assert!(!all.contains("<@U123>"));
    assert!(!all.contains("<https://evil.example"));
    assert!(all.contains("&lt;!channel&gt;"));
    // The fence the reason sits in is not closed by the reason's own.
    let reason = card
        .blocks
        .iter()
        .filter_map(|b| b["text"]["text"].as_str())
        .find(|t| t.starts_with("*Reason*"))
        .unwrap();
    assert_eq!(reason.matches("```").count(), 2, "{reason}");
    // Only the card's own link is a link.
    assert!(all.contains("<https://moatless.example/tasks/req-1|req-1>"));
}

#[test]
fn a_pending_card_shows_exactly_what_its_buttons_carry() {
    let card = render(&notice(), None);
    let all = texts(&card);
    assert!(all.contains("cordon node-a"));
    assert!(all.contains("node-a"));
    let approve = button(&card, APPROVE).unwrap();
    let decline = button(&card, DECLINE).unwrap();
    let carried: ButtonValue = serde_json::from_str(approve["value"].as_str().unwrap()).unwrap();
    assert_eq!(carried.hash, "sha256:abc");
    assert_eq!(carried.task_id, "req-1");
    assert!(approve.get("confirm").is_some(), "Approve asks to confirm");
    assert!(decline.get("confirm").is_none(), "Decline does not");
}

#[test]
fn an_answered_card_has_no_buttons_and_says_who_answered() {
    for (state, says) in [
        (
            NoticeState::Declined { by: "alice".into() },
            "Declined by *alice*",
        ),
        (NoticeState::Expired, "Expired"),
        (NoticeState::Running { by: "alice".into() }, "running"),
        (NoticeState::Succeeded { by: "alice".into() }, "succeeded"),
        (
            NoticeState::Failed {
                by: "alice".into(),
                error: Some("<!here> boom".into()),
            },
            "failed",
        ),
    ] {
        let mut answered = notice();
        answered.state = state;
        let card = render(&answered, None);
        assert!(button(&card, APPROVE).is_none());
        assert!(button(&card, DECLINE).is_none());
        let all = texts(&card);
        assert!(all.contains(says), "{all}");
        assert!(!all.contains("<!here>"));
    }
}

#[test]
fn a_long_dry_run_is_shown_whole_across_sections() {
    let mut long = notice();
    long.reason = "Contain node-a.".to_string();
    let text = "x&".repeat(4000);
    long.preview = Some(json!(text));
    let card = render(&long, None);
    let shown: String = card
        .blocks
        .iter()
        .filter_map(|b| b["text"]["text"].as_str())
        .collect();
    assert_eq!(shown.matches("&amp;").count(), 4000);
    assert!(card.blocks.iter().all(|b| {
        b["text"]["text"]
            .as_str()
            .is_none_or(|t| t.chars().count() <= SECTION_CHARS)
    }));
    assert!(button(&card, APPROVE).is_some());
}

#[test]
fn a_dry_run_too_long_to_show_cannot_be_approved_here() {
    let mut huge = notice();
    huge.preview = Some(json!("y".repeat(200_000)));
    let card = render(&huge, None);
    assert!(button(&card, APPROVE).is_none());
    assert!(card.blocks.len() <= 50);
    assert!(texts(&card).contains("only be answered in its task"));
}
