//! What a proxied Forgejo write made, read from Forgejo's answer, so
//! [`OwnEvents`] names the Task when its webhook arrives.
//!
//! [`OwnEvents`]: moatless_loops::bindings::own_events::OwnEvents

use axum::http::Method;
use moatless_adapter_pull_request::own_event::Made;
use serde_json::Value;

/// A comment or review write: its repository, and what Forgejo's answer names.
pub(super) struct Write {
    pub owner: String,
    pub name: String,
    kind: fn(u64) -> Made,
}

impl Write {
    /// The write at `method path_and_query`, when it makes a comment or a
    /// review. A review's inline comments are named by the review: Forgejo
    /// answers with the review alone.
    pub fn of(method: &Method, path_and_query: &str) -> Option<Self> {
        let path = path_and_query
            .split('?')
            .next()?
            .strip_prefix("/api/v1/repos/")?
            .trim_end_matches('/');
        let segments: Vec<&str> = path.split('/').collect();
        let (owner, name, rest) = match segments.as_slice() {
            [owner, name, rest @ ..] => (*owner, *name, rest),
            _ => return None,
        };
        let kind: fn(u64) -> Made = match (method.as_str(), rest) {
            ("POST", ["issues", _, "comments"]) => Made::IssueComment,
            ("POST", ["pulls", _, "reviews"] | ["pulls", _, "reviews", _]) => Made::Review,
            _ => return None,
        };
        Some(Self {
            owner: owner.to_string(),
            name: name.to_string(),
            kind,
        })
    }

    /// What Forgejo's `response` to this write names.
    pub fn made(&self, response: &[u8]) -> Option<Made> {
        let id = serde_json::from_slice::<Value>(response)
            .ok()?
            .get("id")?
            .as_u64()?;
        Some((self.kind)(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made(method: Method, path: &str, answer: &[u8]) -> Option<(String, String, Made)> {
        let write = Write::of(&method, path)?;
        let made = write.made(answer)?;
        Some((write.owner, write.name, made))
    }

    #[test]
    fn comments_and_reviews_name_their_ids() {
        let answer = br#"{"id": 7}"#;
        assert_eq!(
            made(
                Method::POST,
                "/api/v1/repos/acme/app/issues/3/comments",
                answer
            ),
            Some(("acme".into(), "app".into(), Made::IssueComment(7)))
        );
        assert_eq!(
            made(
                Method::POST,
                "/api/v1/repos/acme/app/pulls/3/reviews",
                answer
            ),
            Some(("acme".into(), "app".into(), Made::Review(7)))
        );
        assert_eq!(
            made(
                Method::POST,
                "/api/v1/repos/acme/app/pulls/3/reviews/7?x=1",
                answer
            ),
            Some(("acme".into(), "app".into(), Made::Review(7)))
        );
    }

    #[test]
    fn a_read_or_another_write_makes_nothing() {
        assert!(Write::of(&Method::GET, "/api/v1/repos/acme/app/issues/3/comments").is_none());
        assert!(Write::of(&Method::POST, "/api/v1/repos/acme/app/pulls").is_none());
        assert!(Write::of(&Method::POST, "/api/v1/repos/acme/app/issues/3/comments").is_some());
        assert_eq!(
            made(
                Method::POST,
                "/api/v1/repos/acme/app/issues/3/comments",
                b"[]"
            ),
            None
        );
    }
}
