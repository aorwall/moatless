//! Which Forgejo writes go out as the instance bot, and the driver credit in
//! the text they post.

use axum::body::Bytes;
use axum::http::Method;
use moatless_core::proxy_rules::NormalPath;
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};
use serde_json::Value;

/// A write under `/api/v1/repos/{owner}/{name}/`, as the bot sees it.
pub(super) struct RepoWrite {
    pub repo: SourceControlRepo,
    /// It posts text, which credits the driver.
    pub authors: bool,
    /// It opens a pull request, which opens as the driver.
    pub opens_pull_request: bool,
}

/// Forgejo writes whose `body` the bot credits the driver in.
const AUTHORS: &[&str] = &[
    "issues",
    "issues/*/comments",
    "pulls/*/reviews",
    "pulls/*/reviews/*",
];

impl RepoWrite {
    /// The write at `method path_and_query` on `host`; `None` outside a
    /// repository, which no bot writes to.
    pub fn of(host: &str, method: &Method, path_and_query: &str) -> Option<Self> {
        let path = NormalPath::parse(path_and_query).ok()?;
        let path = path.as_str();
        let rest = path
            .get(..API_REPOS.len())
            .filter(|head| head.eq_ignore_ascii_case(API_REPOS))
            .map(|_| &path[API_REPOS.len()..])?;
        let mut segments = rest.split('/').filter(|s| !s.is_empty());
        let (owner, name) = (segments.next()?, segments.next()?);
        let rest: Vec<String> = segments.map(str::to_ascii_lowercase).collect();
        let post = method == Method::POST;
        Some(Self {
            repo: SourceControlRepo::new(SourceControlProviderKind::Forgejo, host, owner, name),
            authors: post && AUTHORS.iter().any(|pattern| matches(pattern, &rest)),
            opens_pull_request: post && matches("pulls", &rest),
        })
    }
}

const API_REPOS: &str = "/api/v1/repos/";

fn matches(pattern: &str, rest: &[String]) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    pattern.len() == rest.len() && pattern.iter().zip(rest).all(|(p, s)| *p == "*" || p == s)
}

/// `body` with its JSON `body` field credited to `driver_link`, per
/// [`moatless_source_control::credit_driver`]; unchanged when it is no JSON
/// object.
pub(super) fn credit(body: &Bytes, driver_link: &str) -> Bytes {
    let Ok(Value::Object(mut json)) = serde_json::from_slice::<Value>(body) else {
        return body.clone();
    };
    let text = json.get("body").and_then(Value::as_str).unwrap_or_default();
    let credited = moatless_source_control::credit_driver(text, Some(driver_link));
    json.insert("body".to_string(), Value::String(credited));
    serde_json::to_vec(&json).map_or_else(|_| body.clone(), Bytes::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_issue_or_review_authors_and_a_new_pull_request_opens_as_the_driver() {
        let of = |method, path| RepoWrite::of("git.example.com", &method, path).unwrap();
        let comment = of(Method::POST, "/api/v1/repos/o/r/issues/7/comments");
        assert!(comment.authors && !comment.opens_pull_request);
        assert_eq!(comment.repo.to_string(), "o/r");
        assert!(of(Method::POST, "/api/v1/repos/o/r/pulls/7/reviews/3").authors);
        assert!(!of(Method::POST, "/api/v1/repos/o/r/pulls/7/merge").authors);
        assert!(!of(Method::PATCH, "/api/v1/repos/o/r/issues/7").authors);
        let opened = of(Method::POST, "/api/v1/repos/o/r/pulls");
        assert!(opened.opens_pull_request && !opened.authors);
        assert!(RepoWrite::of("git.example.com", &Method::POST, "/api/v1/orgs/o/hooks").is_none());
    }

    #[test]
    fn the_credit_is_added_once_to_the_body_field() {
        let link = "[@ada](https://git.example.com/ada)";
        let credited = credit(
            &Bytes::from_static(br#"{"body":"Fixed.","event":"COMMENT"}"#),
            link,
        );
        let json: Value = serde_json::from_slice(&credited).unwrap();
        assert_eq!(json["body"], format!("Fixed.\n\nDriven by {link}"));
        assert_eq!(json["event"], "COMMENT");
        assert_eq!(credit(&credited, link), credited);
        assert_eq!(
            credit(&Bytes::from_static(b"[1]"), link),
            Bytes::from_static(b"[1]")
        );
    }
}
