//! The `subject_key` of a pull-request binding:
//! `{kind}:{host[:port]}/{owner}/{repo}#{number}`, as in
//! `github:github.com/acme/api#42`.
//!
//! [`pull_request_key`] writes it, [`parse_pull_request_key`] reads it and the
//! legacy `owner/repo#N` GitHub form, and [`PULL_REQUEST_KEY_PATTERN`] is the
//! same rule for a query that filters on it. The tests pin all three.

use crate::source_control::{GITHUB_HOST, PullRequestRef, SourceControlProviderKind};

/// The `subject_kind` of a binding or message about a pull request, whatever
/// its provider; the key names the provider.
pub const PULL_REQUEST_SUBJECT_KIND: &str = "pull_request";

/// The key a pull-request binding is stored under.
pub fn pull_request_key(pull_request: &PullRequestRef) -> String {
    format!(
        "{}:{}/{}/{}#{}",
        pull_request.provider,
        pull_request.host,
        pull_request.owner,
        pull_request.repo,
        pull_request.number
    )
}

/// The `owner/repo#N` form a GitHub pull request's external event ids embed,
/// which an outside caller may still name a pull request by.
pub fn legacy_pull_request_key(repository: &str, number: u64) -> String {
    format!("{repository}#{number}")
}

/// The pull request a key names, or `None` for any key neither
/// [`pull_request_key`] nor [`legacy_pull_request_key`] could have written.
/// A legacy key names a pull request on [`GITHUB_HOST`].
pub fn parse_pull_request_key(key: &str) -> Option<PullRequestRef> {
    let (path, number) = key.split_once('#')?;
    if number.is_empty()
        || number.len() > MAX_DIGITS
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let (provider, host, repository) = match path.split_once(':') {
        Some((kind, rest)) => {
            let provider = kind.parse::<SourceControlProviderKind>().ok()?;
            let slash = rest.find('/')?;
            let (host, repository) = (&rest[..slash], &rest[slash + 1..]);
            valid_host(host).then_some((provider, host, repository))?
        }
        None => (SourceControlProviderKind::Github, GITHUB_HOST, path),
    };
    let (owner, repo) = repository.split_once('/')?;
    let valid_segment = |s: &str| !s.is_empty() && !s.contains(['/', ':']);
    if !valid_segment(owner) || !valid_segment(repo) {
        return None;
    }
    Some(PullRequestRef {
        provider,
        host: host.to_string(),
        owner: owner.to_string(),
        repo: repo.to_string(),
        number: number.parse().ok()?,
    })
}

/// Lower-case name characters and dots, then an optional 1-5 digit port.
fn valid_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && port.is_none_or(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The most digits a number may have, so it always fits a `bigint` and a `u64`
/// rather than failing the cast of every row in the query that reads it.
const MAX_DIGITS: usize = 18;

/// [`parse_pull_request_key`] as a POSIX regular expression, for a SQL `~`.
///
/// A row it matches has its number in `split_part(key, '#', 2)`, which casts
/// to `bigint`, and its `owner/repo` in `split_part(key, '#', 1)` once a
/// leading `^[a-z]+:[^/]+/` is stripped. The `{1,18}` is [`MAX_DIGITS`].
pub const PULL_REQUEST_KEY_PATTERN: &str =
    "^((github|gitlab|forgejo):[a-z0-9.-]+(:[0-9]{1,5})?/)?[^/#:]+/[^/#:]+#[0-9]{1,18}$";

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[&str] = &[
        "github:github.com/acme/api#42",
        "forgejo:git.example.com:3000/acme/api#7",
        "gitlab:gitlab.com/acme/api#0",
        "github:github.com/acme/api#9999999999999999999",
        "github:GitHub.com/acme/api#1",
        "bitbucket:bitbucket.org/acme/api#1",
        "github:/acme/api#1",
        "github:github.com:/acme/api#1",
        "github:github.com:123456/acme/api#1",
        "github:github.com/acme#1",
        "github:github.com/acme/api/x#1",
        "github:github.com/acme/a:pi#1",
        "octo/repo#42",
        "octo/repo#0",
        "octo/repo#999999999999999999",
        "octo/repo#9999999999999999999",
        "my-org/my.repo_1#7",
        "octo/repo#",
        "octo/repo#4a",
        "octo/repo#-1",
        "octo/repo#1#2",
        "octo#1",
        "/repo#1",
        "octo/#1",
        "octo/repo/extra#1",
        "a#b/c#1",
        "octo/repo",
        "",
    ];

    fn github(owner: &str, repo: &str, number: u64) -> PullRequestRef {
        PullRequestRef {
            provider: SourceControlProviderKind::Github,
            host: GITHUB_HOST.to_string(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        }
    }

    #[test]
    fn a_written_key_parses_back() {
        let pr = github("acme", "api", 42);
        let key = pull_request_key(&pr);
        assert_eq!(key, "github:github.com/acme/api#42");
        assert_eq!(parse_pull_request_key(&key), Some(pr.clone()));
        let forgejo = PullRequestRef {
            provider: SourceControlProviderKind::Forgejo,
            host: "git.example.com:3000".to_string(),
            ..pr
        };
        assert_eq!(
            parse_pull_request_key(&pull_request_key(&forgejo)),
            Some(forgejo)
        );
    }

    #[test]
    fn a_legacy_key_names_a_github_com_pull_request() {
        assert_eq!(legacy_pull_request_key("octo/repo", 42), "octo/repo#42");
        assert_eq!(
            parse_pull_request_key("octo/repo#42"),
            Some(github("octo", "repo", 42))
        );
    }

    #[test]
    fn the_sql_pattern_accepts_exactly_what_the_parser_accepts() {
        let pattern = regex::Regex::new(PULL_REQUEST_KEY_PATTERN).unwrap();
        for key in KEYS {
            assert_eq!(
                pattern.is_match(key),
                parse_pull_request_key(key).is_some(),
                "{key:?}"
            );
        }
    }

    #[test]
    fn the_sql_pattern_names_every_provider() {
        let pattern = regex::Regex::new(PULL_REQUEST_KEY_PATTERN).unwrap();
        for kind in SourceControlProviderKind::ALL {
            let key = format!("{kind}:host/acme/api#1");
            assert!(pattern.is_match(&key), "{key}");
            assert!(parse_pull_request_key(&key).is_some(), "{key}");
        }
    }

    #[test]
    fn only_well_formed_keys_parse() {
        let parsed: Vec<_> = KEYS
            .iter()
            .filter(|key| parse_pull_request_key(key).is_some())
            .collect();
        assert_eq!(
            parsed,
            [
                &"github:github.com/acme/api#42",
                &"forgejo:git.example.com:3000/acme/api#7",
                &"gitlab:gitlab.com/acme/api#0",
                &"octo/repo#42",
                &"octo/repo#0",
                &"octo/repo#999999999999999999",
                &"my-org/my.repo_1#7"
            ]
        );
    }
}
