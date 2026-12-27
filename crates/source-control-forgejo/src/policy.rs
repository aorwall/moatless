//! Forgejo's `policy` facet: the REST writes a sandbox may send, over paths
//! after `/api/v1`. Forgejo serves no GraphQL.

use moatless_ports::source_control::{
    PolicyScope, PullRequestApiWrite, Refusal, SourceControlPolicy, repo_key,
};
use moatless_types::source_control::{PolicyCapability, SourceControlRepo};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;

/// What an allowed write needs beyond an allowed repository.
#[derive(Clone, Copy)]
enum Need {
    Nothing,
    /// A review whose body `event` is `APPROVED` needs
    /// [`PolicyCapability::Approve`].
    Review,
    Capability(PolicyCapability),
}

/// The writes allowed under `/repos/{owner}/{name}/`, each a method set and
/// the lowercased segments after the name, where `*` is one segment.
/// Anything else under a repository (contents, branches, branch protection,
/// hooks, collaborators, keys, settings, releases, review dismissals) is
/// refused.
const WRITES: &[(&[&str], &str, Need)] = &[
    (&["POST"], "pulls", Need::Nothing),
    (&["PATCH"], "pulls/*", Need::Nothing),
    (&["POST"], "pulls/*/update", Need::Nothing),
    (
        &["POST", "DELETE"],
        "pulls/*/requested_reviewers",
        Need::Nothing,
    ),
    (&["POST"], "pulls/*/reviews", Need::Review),
    (&["POST"], "pulls/*/reviews/*", Need::Review),
    (&["DELETE"], "pulls/*/reviews/*", Need::Nothing),
    // Also cancels or schedules `merge_when_checks_succeed`, whatever the body.
    (
        &["POST", "DELETE"],
        "pulls/*/merge",
        Need::Capability(PolicyCapability::Merge),
    ),
    (&["POST"], "issues", Need::Nothing),
    (&["PATCH"], "issues/*", Need::Nothing),
    (&["POST"], "issues/*/comments", Need::Nothing),
    (&["PATCH", "DELETE"], "issues/comments/*", Need::Nothing),
    (
        &["POST", "DELETE"],
        "issues/comments/*/reactions",
        Need::Nothing,
    ),
    (&["POST", "PUT", "DELETE"], "issues/*/labels", Need::Nothing),
    (&["DELETE"], "issues/*/labels/*", Need::Nothing),
    (&["POST", "DELETE"], "issues/*/reactions", Need::Nothing),
    (&["POST"], "statuses/*", Need::Nothing),
    (&["POST"], "actions/workflows/*/dispatches", Need::Nothing),
];

/// Forgejo's rule table. The host is the scope key's, so a repository is
/// allowed only on the instance it was placed from.
#[derive(Debug, Clone)]
pub struct ForgejoPolicy {
    host: String,
}

impl ForgejoPolicy {
    pub fn new(host: &str) -> Self {
        Self {
            host: host.to_ascii_lowercase(),
        }
    }
}

fn is_read(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS")
}

/// `/repos/{owner}/{name}/{rest…}` split with `rest` lowercased, or `None`
/// outside `/repos/`.
fn repository_path(path: &str) -> Option<(&str, &str, Vec<String>)> {
    let mut segments = path.strip_prefix("/repos/")?.split('/');
    let owner = segments.next().filter(|s| !s.is_empty())?;
    let name = segments.next().filter(|s| !s.is_empty())?;
    let rest = segments
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    Some((owner, name, rest))
}

fn rule_for(method: &str, rest: &[String]) -> Option<(&'static str, Need)> {
    WRITES
        .iter()
        .find(|(methods, pattern, _)| {
            let pattern: Vec<&str> = pattern.split('/').collect();
            methods.contains(&method)
                && pattern.len() == rest.len()
                && pattern.iter().zip(rest).all(|(p, s)| *p == "*" || p == s)
        })
        .map(|(_, pattern, need)| (*pattern, *need))
}

/// A JSON object's members in the order sent, every duplicate kept.
struct Members(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> Visitor<'de> for Object {
            type Value = Members;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }

        deserializer.deserialize_map(Object)
    }
}

/// Whether a review body approves: any `event` does, or it is unreadable. A
/// missing event is a pending review, which approves nothing.
///
/// Go matches field names case-insensitively, so every key that case-folds to
/// `event` counts rather than the exact one.
fn review_approves(body: Option<&[u8]>) -> bool {
    let Some(Members(members)) = body.and_then(|b| serde_json::from_slice(b).ok()) else {
        return true;
    };
    members
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("event"))
        .any(|(_, event)| match event {
            Value::Null => false,
            Value::String(event) => {
                event.eq_ignore_ascii_case("APPROVED") || event.eq_ignore_ascii_case("APPROVE")
            }
            _ => true,
        })
}

impl SourceControlPolicy for ForgejoPolicy {
    fn rest_needs_body(&self, method: &str, path: &str) -> bool {
        repository_path(path)
            .and_then(|(_, _, rest)| rule_for(method, &rest))
            .is_some_and(|(_, need)| matches!(need, Need::Review))
    }

    fn check_rest(
        &self,
        scope: &PolicyScope,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(), Refusal> {
        if is_read(method) {
            return Ok(());
        }
        let Some((owner, name, rest)) = repository_path(path) else {
            return Err(Refusal::new(
                "outside_repos",
                format!(
                    "The Forgejo proxy allows no {method} outside /repos/: a sandbox writes only \
                     to its workspace's repositories, never an org, user or the instance"
                ),
            ));
        };
        if !scope.allows(&repo_key(&self.host, owner, name)) {
            return Err(Refusal::repo_scope(&self.host, owner, name));
        }
        let Some((pattern, need)) = rule_for(method, &rest) else {
            return Err(Refusal::new(
                "denied_write",
                format!(
                    "The Forgejo proxy allows no {method} {path}: a sandbox may not change a \
                     repository's contents, branches, protection, hooks, collaborators or \
                     settings through the API"
                ),
            ));
        };
        match need {
            Need::Nothing => Ok(()),
            Need::Review if !review_approves(body) => Ok(()),
            Need::Review => scope.require(PolicyCapability::Approve, pattern),
            Need::Capability(capability) => scope.require(capability, pattern),
        }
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
}

#[cfg(test)]
mod tests {
    use moatless_types::source_control::SourceControlProviderKind;

    use super::*;

    const HOST: &str = "git.example.com";

    fn decide(
        capabilities: &[PolicyCapability],
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(), &'static str> {
        let mut scope = PolicyScope::default();
        scope.place(&repo_key(HOST, "soaplabs", "moatless"), Some("main"));
        scope.grant(capabilities.iter().copied());
        ForgejoPolicy::new(HOST)
            .check_rest(&scope, method, path, body.map(str::as_bytes))
            .map_err(|r| r.rule)
    }

    #[test]
    fn pull_request_and_issue_work_is_allowed_on_a_placed_repository() {
        for (method, path) in [
            ("GET", "/repos/elsewhere/x/hooks"),
            ("POST", "/repos/soaplabs/moatless/pulls"),
            ("PATCH", "/repos/soaplabs/moatless/pulls/7"),
            ("POST", "/repos/soaplabs/moatless/pulls/7/update"),
            ("POST", "/repos/soaplabs/moatless/issues/7/comments"),
            ("PATCH", "/repos/soaplabs/moatless/issues/comments/9"),
            ("DELETE", "/repos/soaplabs/moatless/pulls/7/reviews/3"),
            ("POST", "/repos/soaplabs/moatless/statuses/abc123"),
        ] {
            assert_eq!(decide(&[], method, path, None), Ok(()), "{method} {path}");
        }
    }

    #[test]
    fn org_user_and_instance_writes_and_other_repositories_are_refused() {
        assert_eq!(
            decide(&[], "POST", "/repos/soaplabs/other/issues", None),
            Err("repo_scope")
        );
        for (method, path) in [
            ("POST", "/orgs/soaplabs/hooks"),
            ("PATCH", "/orgs/soaplabs"),
            ("POST", "/orgs/soaplabs/repos"),
            ("PUT", "/teams/1/members/eve"),
            ("POST", "/user/repos"),
            ("POST", "/repos/migrate"),
        ] {
            assert_eq!(
                decide(&[], method, path, None),
                Err("outside_repos"),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn hooks_protection_collaborators_and_settings_are_refused_on_a_placed_repository() {
        let all = [PolicyCapability::Merge, PolicyCapability::Approve];
        for (method, path) in [
            ("POST", "/repos/soaplabs/moatless/hooks"),
            ("PATCH", "/repos/soaplabs/moatless/hooks/1"),
            ("POST", "/repos/soaplabs/moatless/branch_protections"),
            ("PATCH", "/repos/soaplabs/moatless/branch_protections/main"),
            ("DELETE", "/repos/soaplabs/moatless/branch_protections/main"),
            ("PUT", "/repos/soaplabs/moatless/collaborators/eve"),
            ("PATCH", "/repos/soaplabs/moatless"),
            ("DELETE", "/repos/soaplabs/moatless"),
            ("POST", "/repos/soaplabs/moatless/contents/README.md"),
            ("POST", "/repos/soaplabs/moatless/keys"),
            ("POST", "/repos/soaplabs/moatless/transfer"),
            (
                "POST",
                "/repos/soaplabs/moatless/pulls/7/reviews/3/dismissals",
            ),
        ] {
            assert_eq!(
                decide(&all, method, path, None),
                Err("denied_write"),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn an_approving_review_needs_the_approve_capability() {
        let path = "/repos/soaplabs/moatless/pulls/7/reviews";
        let approve = Some(r#"{"event":"APPROVED","body":"lgtm"}"#);
        assert_eq!(decide(&[], "POST", path, approve), Err("approve"));
        assert_eq!(
            decide(&[PolicyCapability::Approve], "POST", path, approve),
            Ok(())
        );
        for event in ["COMMENT", "REQUEST_CHANGES", "PENDING"] {
            let body = format!(r#"{{"event":"{event}","body":"x"}}"#);
            assert_eq!(decide(&[], "POST", path, Some(&body)), Ok(()), "{event}");
        }
        assert_eq!(decide(&[], "POST", path, Some(r#"{"body":"x"}"#)), Ok(()));
        assert_eq!(decide(&[], "POST", path, Some("not json")), Err("approve"));
        assert_eq!(
            decide(&[], "POST", path, Some(r#"{"event":1}"#)),
            Err("approve")
        );
        let submit = "/repos/soaplabs/moatless/pulls/7/reviews/3";
        assert_eq!(
            decide(&[], "POST", submit, Some(r#"{"event":"approve"}"#)),
            Err("approve")
        );
    }

    // Forgejo binds the review body with Go's JSON decoder, which matches
    // field names case-insensitively: `EVENT` is `event` upstream.
    #[test]
    fn an_approving_review_under_a_differently_cased_key_needs_the_approve_capability() {
        let path = "/repos/soaplabs/moatless/pulls/7/reviews";
        for body in [
            r#"{"EVENT":"APPROVED","body":"lgtm"}"#,
            r#"{"Event":"APPROVED"}"#,
            r#"{"event":"COMMENT","Event":"APPROVED"}"#,
            r#"{"event":"APPROVED","event":"COMMENT"}"#,
        ] {
            assert_eq!(
                decide(&[], "POST", path, Some(body)),
                Err("approve"),
                "{body}"
            );
        }
    }

    #[test]
    fn a_merge_or_scheduled_merge_needs_the_merge_capability() {
        let path = "/repos/soaplabs/moatless/pulls/7/merge";
        let scheduled = Some(r#"{"Do":"merge","merge_when_checks_succeed":true}"#);
        assert_eq!(decide(&[], "POST", path, scheduled), Err("merge"));
        assert_eq!(decide(&[], "DELETE", path, None), Err("merge"));
        assert_eq!(
            decide(&[], "POST", "/repos/soaplabs/moatless/PULLS/7/Merge", None),
            Err("merge")
        );
        assert_eq!(
            decide(&[PolicyCapability::Merge], "POST", path, scheduled),
            Ok(())
        );
    }

    #[test]
    fn a_repository_placed_on_another_host_is_not_this_one() {
        let mut scope = PolicyScope::default();
        scope.place(&repo_key("github.com", "soaplabs", "moatless"), None);
        let refused = ForgejoPolicy::new(HOST).check_rest(
            &scope,
            "POST",
            "/repos/soaplabs/moatless/issues",
            None,
        );
        assert_eq!(refused.map_err(|r| r.rule), Err("repo_scope"));
    }

    #[test]
    fn only_a_review_reads_its_body_and_each_pull_request_write_is_allowed() {
        let policy = ForgejoPolicy::new(HOST);
        assert!(policy.rest_needs_body("POST", "/repos/a/b/pulls/1/reviews"));
        assert!(!policy.rest_needs_body("POST", "/repos/a/b/pulls/1/merge"));
        let repo = SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            HOST,
            "soaplabs",
            "moatless",
        );
        for write in [
            PullRequestApiWrite::Create,
            PullRequestApiWrite::Edit(7),
            PullRequestApiWrite::Comment(7),
        ] {
            let (method, path) = policy.pull_request_write(&repo, write);
            assert_eq!(decide(&[], method, &path, None), Ok(()), "{write:?}");
        }
    }
}
