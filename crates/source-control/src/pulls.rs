//! The pull request and comment JSON that GitHub and Forgejo answer with in
//! the same shape.

use moatless_ports::source_control::{
    PostedComment, PullRequest, PullRequestEdit, PullRequestState,
};
use serde::Deserialize;

/// A pull request as `/repos/{owner}/{repo}/pulls` answers it.
#[derive(Debug, Deserialize)]
pub struct WirePullRequest {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    /// Only a single read reports it; a listing reports `merged_at`.
    #[serde(default)]
    pub merged: Option<bool>,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub draft: Option<bool>,
    #[serde(default)]
    pub html_url: String,
    pub head: WireBranch,
    pub base: WireBranch,
    #[serde(default)]
    pub user: Option<WireUser>,
}

#[derive(Debug, Deserialize)]
pub struct WireBranch {
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Absent when the head's fork was deleted.
    #[serde(default)]
    pub repo: Option<WireRepository>,
}

#[derive(Debug, Deserialize)]
pub struct WireRepository {
    pub full_name: String,
}

#[derive(Debug, Deserialize)]
pub struct WireUser {
    pub login: String,
}

impl WirePullRequest {
    /// Whether the head branch is `head` of the repository `full_name`.
    pub fn heads(&self, full_name: &str, head: &str) -> bool {
        self.head.ref_name == head
            && self
                .head
                .repo
                .as_ref()
                .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(full_name))
    }
}

impl From<WirePullRequest> for PullRequest {
    fn from(pr: WirePullRequest) -> Self {
        let state = if pr.merged == Some(true) || pr.merged_at.is_some() {
            PullRequestState::Merged
        } else if pr.state == "open" {
            PullRequestState::Open
        } else {
            PullRequestState::Closed
        };
        Self {
            number: pr.number,
            title: pr.title,
            body: pr.body.filter(|body| !body.is_empty()),
            state,
            draft: pr.draft.unwrap_or(false),
            html_url: pr.html_url,
            head_ref: pr.head.ref_name,
            base_ref: pr.base.ref_name,
            author: pr.user.map(|user| user.login),
        }
    }
}

/// An issue comment as `/issues/{number}/comments` answers it.
#[derive(Debug, Deserialize)]
pub struct WireComment {
    pub id: u64,
    #[serde(default)]
    pub html_url: String,
}

impl From<WireComment> for PostedComment {
    fn from(comment: WireComment) -> Self {
        Self {
            id: comment.id,
            html_url: comment.html_url,
        }
    }
}

/// The body of an edit: only the fields `edit` names, so an absent one keeps
/// its value.
pub fn edit_body(edit: &PullRequestEdit) -> serde_json::Value {
    let mut body = serde_json::Map::new();
    for (key, value) in [
        ("title", &edit.title),
        ("body", &edit.body),
        ("base", &edit.base),
    ] {
        if let Some(value) = value {
            body.insert(key.to_string(), serde_json::Value::from(value.as_str()));
        }
    }
    body.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listed_pull_request_reads_merged_from_merged_at() {
        let pr: WirePullRequest = serde_json::from_value(serde_json::json!({
            "number": 3, "title": "t", "body": "", "state": "closed",
            "merged_at": "2026-01-01T00:00:00Z", "html_url": "https://h/o/r/pulls/3",
            "head": {"ref": "feature", "repo": {"full_name": "o/r"}},
            "base": {"ref": "main"}, "user": {"login": "me"},
        }))
        .unwrap();
        assert!(pr.heads("O/R", "feature"));
        let pr = PullRequest::from(pr);
        assert_eq!(pr.state, PullRequestState::Merged);
        assert_eq!(pr.body, None);
        assert_eq!(pr.author.as_deref(), Some("me"));
    }
}
