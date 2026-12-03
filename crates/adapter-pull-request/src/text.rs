//! Message texts for pull request events that read the same on every
//! provider.

use std::fmt::Write;

/// Task message for a synchronized PR update.
pub fn pr_synchronized_text(
    sender: &str,
    pr_number: u64,
    head_ref: &str,
    html_url: &str,
    before: &str,
    after: &str,
) -> String {
    let mut text = format!("**@{sender}** pushed new commits to PR #{pr_number} (`{head_ref}`)\n");

    if !html_url.is_empty() {
        let _ = writeln!(text, "{html_url}");
    }

    if !before.is_empty() && !after.is_empty() {
        let short_before = &before[..7.min(before.len())];
        let short_after = &after[..7.min(after.len())];
        let _ = writeln!(text, "\n`{short_before}` → `{short_after}`");
    }

    text
}

/// Task message for an `issue_comment` webhook. Carries the PR/issue number and
/// the numeric comment id so the agent can reply without guessing ids.
pub fn issue_comment_text(sender: &str, number: u64, comment_id: u64, body: &str) -> String {
    format!("**@{sender}** commented on #{number} (comment id: {comment_id}):\n\n{body}")
}

/// Task message for an edited conversation comment, carrying its whole new
/// body: the webhook holds the old body only as `changes.body.from`.
pub fn issue_comment_edited_text(sender: &str, number: u64, comment_id: u64, body: &str) -> String {
    format!(
        "**@{sender}** edited a comment on #{number} (comment id: {comment_id}). It now reads:\n\n{body}"
    )
}

/// The line [`review_comment_text`] writes for a comment that opens its own
/// thread. Each provider's reply instructions interpolate it, so
/// the agent is told to decide on the string a message actually carries.
pub const NEW_THREAD_MARKER: &str = "> Starts a new thread — replies to nobody";

/// The line [`review_comment_text`] writes for a comment with a parent, ahead
/// of the parent's id. Interpolated into the instructions like
/// [`NEW_THREAD_MARKER`].
pub const IN_REPLY_MARKER: &str = "> In reply to comment";

/// Inputs for [`review_comment_text`] — grouped to keep the signature small.
pub struct ReviewCommentText<'a> {
    pub sender: &'a str,
    pub path: &'a str,
    pub start_line: Option<u64>,
    pub line: Option<u64>,
    pub html_url: &'a str,
    pub comment_id: u64,
    pub in_reply_to_id: Option<u64>,
    pub body: &'a str,
}

/// Task message for an inline comment on one line of the diff.
pub fn review_comment_text(p: &ReviewCommentText<'_>) -> String {
    let mut text = format!("**@{}** commented on `{}`", p.sender, p.path);

    match (p.start_line, p.line) {
        (Some(start), Some(end)) if start != end => {
            let _ = write!(text, " (lines {start}-{end})");
        }
        (_, Some(ln)) => {
            let _ = write!(text, " (line {ln})");
        }
        _ => {}
    }
    text.push_str(":\n");

    if !p.html_url.is_empty() {
        let _ = writeln!(text, "{}", p.html_url);
    }
    let _ = writeln!(text, "Comment id: {}", p.comment_id);

    // State both cases. An absent `in_reply_to_id` is the fact that settles
    // whether the comment is addressed to the agent, and rendering only the
    // reply case leaves the agent to read meaning into a missing line.
    match p.in_reply_to_id {
        Some(reply_id) => {
            let _ = write!(text, "\n{IN_REPLY_MARKER} {reply_id}\n");
        }
        None => {
            let _ = write!(text, "\n{NEW_THREAD_MARKER}\n");
        }
    }

    let _ = write!(text, "\n{}", p.body);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_comment_text_carries_number_and_comment_id() {
        let text = issue_comment_text("alice", 42, 123_456, "looks good");
        assert_eq!(
            text,
            "**@alice** commented on #42 (comment id: 123456):\n\nlooks good"
        );
    }

    #[test]
    fn review_comment_text_carries_comment_id() {
        let text = review_comment_text(&ReviewCommentText {
            sender: "alice",
            path: "src/lib.rs",
            start_line: None,
            line: Some(10),
            html_url: "https://github.com/o/r/pull/42#discussion_r777",
            comment_id: 777,
            in_reply_to_id: None,
            body: "rename this",
        });
        assert!(text.contains("**@alice** commented on `src/lib.rs` (line 10):"));
        assert!(text.contains("https://github.com/o/r/pull/42#discussion_r777"));
        assert!(text.contains("Comment id: 777"));
        assert!(!text.contains("```diff"));
        assert!(text.ends_with("rename this"));
    }

    #[test]
    fn review_comment_text_states_whether_the_comment_replies_to_anything() {
        let mut p = ReviewCommentText {
            sender: "alice",
            path: "src/lib.rs",
            start_line: None,
            line: Some(10),
            html_url: "",
            comment_id: 777,
            in_reply_to_id: None,
            body: "rename this",
        };
        assert!(review_comment_text(&p).contains(NEW_THREAD_MARKER));

        p.in_reply_to_id = Some(555);
        let reply = review_comment_text(&p);
        assert!(reply.contains(&format!("{IN_REPLY_MARKER} 555")));
        assert!(!reply.contains(NEW_THREAD_MARKER));
    }
}
