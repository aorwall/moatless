//! [`GithubPolicy`]'s rule table and the review-event reading both of its
//! request kinds share.

use moatless_ports::source_control::{
    GraphqlOperations, PolicyScope, PullRequestApiWrite, Refusal, SourceControlPolicy,
};
use moatless_types::source_control::SourceControlRepo;

use super::{graphql, rest};

/// GitHub's rule table, over `api.github.com` paths.
#[derive(Debug, Default, Clone, Copy)]
pub struct GithubPolicy;

impl SourceControlPolicy for GithubPolicy {
    fn rest_needs_body(&self, method: &str, path: &str) -> bool {
        rest::needs_body(method, path)
    }

    fn check_rest(
        &self,
        scope: &PolicyScope,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(), Refusal> {
        if rest::is_read(method) {
            return Ok(());
        }
        rest::check(scope, method, path, body)
    }

    fn pull_request_write(
        &self,
        repo: &SourceControlRepo,
        write: PullRequestApiWrite,
    ) -> (&'static str, String) {
        let base = format!("/repos/{}/{}", repo.owner(), repo.name());
        match write {
            PullRequestApiWrite::Create => ("POST", format!("{base}/pulls")),
            PullRequestApiWrite::Edit(number) => ("PATCH", format!("{base}/pulls/{number}")),
            PullRequestApiWrite::Comment(number) => {
                ("POST", format!("{base}/issues/{number}/comments"))
            }
            PullRequestApiWrite::Reply { number, comment } => (
                "POST",
                format!("{base}/pulls/{number}/comments/{comment}/replies"),
            ),
        }
    }

    fn read_graphql(&self, body: &[u8]) -> Result<GraphqlOperations, Refusal> {
        let document = graphql::Document::parse(body)?;
        Ok(GraphqlOperations {
            mutations: document.mutation_names().map(str::to_string).collect(),
            writes: document.writes(),
            nodes: document.nodes(),
            schema_only: document.schema_only(),
        })
    }

    fn check_graphql(&self, scope: Option<&PolicyScope>, body: &[u8]) -> Result<(), Refusal> {
        let document = graphql::Document::parse(body)?;
        graphql::check(&document, scope)
    }
}

/// Whether a review's `event` approves. An event that cannot be read counts as
/// `APPROVE`; a missing one opens a pending review, which approves nothing.
pub(super) fn review_event_approves(event: Option<&serde_json::Value>) -> bool {
    match event {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::String(event)) => event.eq_ignore_ascii_case("APPROVE"),
        Some(_) => true,
    }
}

/// [`review_event_approves`] for a REST review body.
pub(super) fn review_needs_approve(body: Option<&[u8]>) -> bool {
    body.and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
        .and_then(|value| {
            value
                .as_object()
                .map(|o| review_event_approves(o.get("event")))
        })
        .unwrap_or(true)
}

#[cfg(test)]
pub(crate) mod tests {
    use moatless_ports::source_control::repo_key;
    use moatless_types::source_control::{GITHUB_HOST, PolicyCapability};

    use super::*;

    /// `soaplabs/moatless` placed with default branch `develop`, plus
    /// `capabilities` and `soaplabs/extra`.
    pub(crate) fn scope(capabilities: &[PolicyCapability]) -> PolicyScope {
        let mut scope = PolicyScope::default();
        scope.place(
            &repo_key(GITHUB_HOST, "soaplabs", "moatless"),
            Some("develop"),
        );
        scope.place(&repo_key(GITHUB_HOST, "soaplabs", "extra"), None);
        scope.grant(capabilities.iter().copied());
        scope
    }

    #[test]
    fn each_pull_request_write_is_checked_as_its_rest_request() {
        let repo = SourceControlRepo::github("soaplabs", "moatless");
        let policy = GithubPolicy;
        for write in [
            PullRequestApiWrite::Create,
            PullRequestApiWrite::Edit(7),
            PullRequestApiWrite::Comment(7),
            PullRequestApiWrite::Reply {
                number: 7,
                comment: 42,
            },
        ] {
            let (method, path) = policy.pull_request_write(&repo, write);
            assert_eq!(policy.check_rest(&scope(&[]), method, &path, None), Ok(()));
        }
        let other = SourceControlRepo::github("soaplabs", "other");
        let (method, path) = policy.pull_request_write(&other, PullRequestApiWrite::Create);
        let refused = policy.check_rest(&scope(&[]), method, &path, None);
        assert_eq!(refused.map_err(|r| r.rule), Err("repo_scope"));
    }
}
