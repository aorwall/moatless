//! The external event ids pull request events are recorded under, each led by
//! the provider's name.
//!
//! Providers number comment/review/check/run ids per host but pull requests
//! per repository, so a PR-level id carries `owner/repo#number`
//! ([`PullRequestSubject::legacy_key`]): a bare number would collide across
//! repositories in `task_inbox` and `task_outbound_events`.
//!
//! Migration `0148` rewrote the old `github:pr:<action>:<number>` ids in place.
//! Never alias the two shapes: readers match on the id alone.

use moatless_types::source_control::SourceControlProviderKind;

use super::subject::PullRequestSubject;

/// `<provider>:ic:<id>` - issue comment, also used for PR conversation
/// comments.
pub fn issue_comment(provider: SourceControlProviderKind, id: u64) -> String {
    format!("{provider}:ic:{id}")
}

/// The prefix [`aliases`] and [`comment_target_from_id`] recognise an
/// edited conversation comment's id by.
const COMMENT_EDITED_PREFIX: &str = "github:ic-edited:";

/// `github:ic-edited:<owner>/<repo>#<number>:<id>:<digest>` - conversation
/// comment `id` edited to the body [`edit_digest`] digests as `comment`.
pub fn issue_comment_edited(subject: &PullRequestSubject, id: u64, digest: &str) -> String {
    format!(
        "{COMMENT_EDITED_PREFIX}{}:{id}:{digest}",
        subject.legacy_key()
    )
}

/// `github:ic-edit:<owner>/<repo>:<digest>` - a conversation comment body the
/// Task wrote.
///
/// No comment id: a GraphQL edit names the comment by node id only, so [`aliases`] reattaches it to the edited event instead.
pub fn issue_comment_edit(owner: &str, repo: &str, digest: &str) -> String {
    issue_comment_edit_on(&format!("{owner}/{repo}"), digest)
}

fn issue_comment_edit_on(repo_full_name: &str, digest: &str) -> String {
    format!("github:ic-edit:{repo_full_name}:{digest}")
}

/// `<provider>:rc:<id>` - pull request review (inline) comment.
pub fn review_comment(provider: SourceControlProviderKind, id: u64) -> String {
    format!("{provider}:rc:{id}")
}

/// `<provider>:rv:<id>` - pull request review submission.
pub fn review(provider: SourceControlProviderKind, id: u64) -> String {
    format!("{provider}:rv:{id}")
}

/// `<provider>:rv-delivery:<delivery>` - a review submission whose id the
/// driver could not find, keyed by the webhook delivery that reported it.
pub fn review_delivery(provider: SourceControlProviderKind, delivery_id: &str) -> String {
    format!("{provider}:rv-delivery:{delivery_id}")
}

/// `<provider>:pr:<action>:<owner>/<repo>#<number>[:<sha>]` - PR-level event.
pub fn pr_event(action: &str, subject: &PullRequestSubject, sha: Option<&str>) -> String {
    let key = subject.legacy_key();
    let provider = subject.provider();
    match sha {
        Some(s) if !s.is_empty() => format!("{provider}:pr:{action}:{key}:{s}"),
        _ => format!("{provider}:pr:{action}:{key}"),
    }
}

/// The action of a PR-level id from [`pr_event`], whatever its provider.
fn pr_action(external_id: &str) -> Option<&str> {
    let (_provider, rest) = external_id.split_once(':')?;
    rest.strip_prefix("pr:")?.split(':').next()
}

/// `github:pr:check_run_trigger:<owner>/<repo>#<number>:<sha>` - a check-run
/// trigger on head `sha`. A trigger that adds skills appends them to `sha`.
pub fn check_run_trigger(subject: &PullRequestSubject, sha: &str) -> String {
    pr_event("check_run_trigger", subject, Some(sha))
}

/// `<provider>:ci:<owner>/<repo>:<sha>:<name>` - a finished CI run on a head.
///
/// Keyed by commit and name so a rerun on the same head collapses like
/// [`check_run`]. The name goes last: it may hold `:`.
pub fn ci_run(subject: &PullRequestSubject, head_sha: &str, name: &str) -> String {
    format!(
        "{}:ci:{}/{}:{head_sha}:{name}",
        subject.provider(),
        subject.owner(),
        subject.repo()
    )
}

/// `<provider>:ci-post-merge:<owner>/<repo>:<sha>:<name>` - a finished run on
/// the base branch after a pull request merged.
pub fn ci_post_merge(subject: &PullRequestSubject, head_sha: &str, name: &str) -> String {
    format!(
        "{}:ci-post-merge:{}/{}:{head_sha}:{name}",
        subject.provider(),
        subject.owner(),
        subject.repo()
    )
}

/// Whether `external_id` names a check run that triggered a loop.
pub fn is_check_run_trigger(external_id: &str) -> bool {
    pr_action(external_id) == Some("check_run_trigger")
}

/// `github:pr:opened:<owner>/<repo>#<number>`.
pub fn pr_opened(subject: &PullRequestSubject) -> String {
    pr_event("opened", subject, None)
}

/// `github:pr:synchronize:<owner>/<repo>#<number>:<sha>`, for tests: the
/// webhook mints it through [`pr_event`] because its sha may be absent.
pub fn pr_synchronize(subject: &PullRequestSubject, sha: &str) -> String {
    pr_event("synchronize", subject, Some(sha))
}

/// The prefix [`aliases`] recognises a `synchronize` id by.
const SYNCHRONIZE_PREFIX: &str = "github:pr:synchronize:";

/// The prefix [`aliases`] recognises an `edited` id by.
const EDITED_PREFIX: &str = "github:pr:edited:";

/// `github:pr:edited:<owner>/<repo>#<number>:<digest>`, where `digest` is
/// [`edit_digest`] of the field the edit changed.
pub fn pr_edited(subject: &PullRequestSubject, digest: &str) -> String {
    pr_event("edited", subject, Some(digest))
}

/// `github:pr-edit:<owner>/<repo>:<digest>` - a pull request field the Task
/// wrote. No PR number: a GraphQL edit names the PR by node id only, so
/// [`aliases`] reattaches it to the `edited` event instead.
pub fn pr_edit(owner: &str, repo: &str, digest: &str) -> String {
    pr_edit_on(&format!("{owner}/{repo}"), digest)
}

fn pr_edit_on(repo_full_name: &str, digest: &str) -> String {
    format!("github:pr-edit:{repo_full_name}:{digest}")
}

/// A pull request `field` (`title`, `body` or `base`) holding `value`, the same
/// whether read off the proxied write or the webhook. `\r` is dropped: the web
/// editor saves CRLF where an API client sends LF.
pub fn edit_digest(field: &str, value: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(field.as_bytes());
    hasher.update([0]);
    hasher.update(value.replace('\r', "").as_bytes());
    hex::encode(&hasher.finalize()[..12])
}

/// Whether `external_id` names a pull request's title, description or base
/// being edited.
pub fn is_edited(external_id: &str) -> bool {
    pr_action(external_id) == Some("edited")
}

/// Whether `external_id` names a pull request being opened.
pub fn is_opened(external_id: &str) -> bool {
    pr_action(external_id) == Some("opened")
}

/// Whether `external_id` names a pull request being reopened.
pub fn is_reopened(external_id: &str) -> bool {
    pr_action(external_id) == Some("reopened")
}

/// Whether `external_id` names a push to a pull request's branch.
pub fn is_synchronize(external_id: &str) -> bool {
    pr_action(external_id) == Some("synchronize")
}

/// `github:push:<owner>/<repo>:<sha>` - a sha the Task pushed.
///
/// Carries no PR number, since the sandbox files the claim before the PR exists
/// on the first push; [`aliases`] reattaches it to the `synchronize` event
/// instead.
pub fn push(owner: &str, repo: &str, sha: &str) -> String {
    push_on(&format!("{owner}/{repo}"), sha)
}

fn push_on(repo_full_name: &str, sha: &str) -> String {
    format!("github:push:{repo_full_name}:{sha}")
}

/// `github:pr:merged:<owner>/<repo>#<number>` - the merged-PR notification.
///
/// Distinct from `github:pr:closed:...` (the auto-close notice's namespace):
/// sharing an id would let whichever ran first suppress the other's receipt.
pub fn pr_merged(subject: &PullRequestSubject) -> String {
    pr_event("merged", subject, None)
}

/// A failed `check_run`: the check its run belongs to, on one commit.
pub struct CheckRunKey<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub head_sha: &'a str,
    /// `check_run.app.id`: a check name is unique only within its GitHub App.
    pub app_id: u64,
    pub name: &'a str,
    /// The run itself, used only when there is no sha to key on.
    pub run_id: u64,
}

/// `github:cr:<owner>/<repo>:<sha>:<app_id>:<name>` - a failed `check_run`.
///
/// Keyed by commit rather than run id, so a rerun of the same check on the
/// same head collapses in `task_inbox` while a new commit's failure notifies.
/// Without a sha it falls back to `github:cr:<run_id>`. The name goes last
/// because it may itself contain `:`.
pub fn check_run(key: &CheckRunKey<'_>) -> String {
    let CheckRunKey {
        owner,
        repo,
        head_sha,
        app_id,
        name,
        run_id,
    } = key;
    if head_sha.is_empty() {
        format!("github:cr:{run_id}")
    } else {
        format!("github:cr:{owner}/{repo}:{head_sha}:{app_id}:{name}")
    }
}

/// Whether `external_id` names a `check_run`, which no Task ever authors.
pub fn is_check_run(external_id: &str) -> bool {
    external_id.starts_with("github:cr:")
}

/// `github:cs:<id>` - `check_suite` completion.
pub fn check_suite(id: u64) -> String {
    format!("github:cs:{id}")
}

/// `github:wfrun:<id>` - post-merge `workflow_run` completion on the base
/// branch. Keyed by the run id so each workflow run notifies at most once.
pub fn workflow_run(id: u64) -> String {
    format!("github:wfrun:{id}")
}

/// `github:wfpass:<owner>/<repo>:<sha>` - every push workflow on a base-branch
/// commit passed. Keyed by the commit, so the two runs finishing last
/// together notify a task once.
pub fn pipeline_passed(owner: &str, repo: &str, sha: &str) -> String {
    format!("github:wfpass:{owner}/{repo}:{sha}")
}

/// `github:conflict:<owner>/<repo>#<number>:<sha>` - merge-conflict
/// notification.
///
/// Keyed by the PR head sha: re-checking the same head is deduped, but a new
/// push that is still conflicted re-notifies.
pub fn merge_conflict(subject: &PullRequestSubject, sha: &str) -> String {
    let key = subject.legacy_key();
    let provider = subject.provider();
    if sha.is_empty() {
        format!("{provider}:conflict:{key}")
    } else {
        format!("{provider}:conflict:{key}:{sha}")
    }
}

/// Kind + numeric id of a comment reaction target.
pub enum CommentTarget {
    Issue(u64),
    Review(u64),
}

/// Parse an external id into a comment kind + id usable by the reactions API.
/// Only `<provider>:ic:<id>`, an edited conversation comment's id, and
/// `<provider>:rc:<id>` are valid reaction targets.
pub fn comment_target_from_id(external_id: &str) -> Option<CommentTarget> {
    let (_provider, rest) = external_id.split_once(':')?;
    if let Some(rest) = rest.strip_prefix("ic:") {
        return rest.parse::<u64>().ok().map(CommentTarget::Issue);
    }
    if let Some((_, id)) = external_id
        .strip_prefix(COMMENT_EDITED_PREFIX)
        .and_then(|rest| rest.rsplit_once(':'))
        .and_then(|(head, _digest)| head.rsplit_once(':'))
    {
        return id.parse::<u64>().ok().map(CommentTarget::Issue);
    }
    if let Some(rest) = rest.strip_prefix("rc:") {
        return rest.parse::<u64>().ok().map(CommentTarget::Review);
    }
    None
}

/// The ids a stored row may carry for the same event.
///
/// A `synchronize` id aliases onto the [`push`] claim naming the Task that
/// pushed, and an edit onto its [`pr_edit`] or [`issue_comment_edit`] claim. A
/// PR-level id never aliases its old number-only shape: migration `0148`
/// rewrote those rows instead.
pub fn aliases(external_id: &str) -> Vec<String> {
    // Ahead of the digit test below: a sha is hex, so a `synchronize` id would
    // fall out of it with no alias.
    if let Some(rest) = external_id.strip_prefix(SYNCHRONIZE_PREFIX) {
        let mut out = vec![external_id.to_string()];
        if let Some((subject_key, sha)) = rest.rsplit_once(':')
            && let Some((repo_full_name, _number)) = subject_key.rsplit_once('#')
            && !sha.is_empty()
            && !repo_full_name.is_empty()
        {
            out.push(push_on(repo_full_name, sha));
        }
        return out;
    }
    if let Some(rest) = external_id.strip_prefix(EDITED_PREFIX) {
        let mut out = vec![external_id.to_string()];
        if let Some((subject_key, digest)) = rest.rsplit_once(':')
            && let Some((repo_full_name, _number)) = subject_key.rsplit_once('#')
            && !digest.is_empty()
            && !repo_full_name.is_empty()
        {
            out.push(pr_edit_on(repo_full_name, digest));
        }
        return out;
    }

    if let Some(rest) = external_id.strip_prefix(COMMENT_EDITED_PREFIX) {
        let mut out = vec![external_id.to_string()];
        if let Some((head, digest)) = rest.rsplit_once(':')
            && let Some((repo_full_name, _number)) = head
                .rsplit_once(':')
                .and_then(|(subject_key, _id)| subject_key.rsplit_once('#'))
            && !digest.is_empty()
            && !repo_full_name.is_empty()
        {
            out.push(issue_comment_edit_on(repo_full_name, digest));
        }
        return out;
    }

    let tail = external_id.rsplit(':').next().unwrap_or("");
    if tail.is_empty() || !tail.chars().all(|c| c.is_ascii_digit()) {
        return vec![external_id.to_string()];
    }

    if external_id.starts_with("github:ic:") || external_id.starts_with("github:rc:") {
        return vec![external_id.to_string(), tail.to_string()];
    }

    vec![external_id.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_formats() {
        let github = SourceControlProviderKind::Github;
        assert_eq!(issue_comment(github, 12345), "github:ic:12345");
        assert_eq!(review_comment(github, 99), "github:rc:99");
        assert_eq!(review(github, 7), "github:rv:7");
        let forgejo = SourceControlProviderKind::Forgejo;
        assert_eq!(review_comment(forgejo, 99), "forgejo:rc:99");
        assert_eq!(aliases("forgejo:rc:99"), vec!["forgejo:rc:99".to_string()]);
        assert!(matches!(
            comment_target_from_id("forgejo:rc:99"),
            Some(CommentTarget::Review(99))
        ));
    }

    fn subject(repo: &str, number: u64) -> PullRequestSubject {
        PullRequestSubject::github("acme", repo, number)
    }

    #[test]
    fn pr_event_formats() {
        let pr = subject("widgets", 42);
        assert_eq!(
            pr_event("opened", &pr, None),
            "github:pr:opened:acme/widgets#42"
        );
        assert_eq!(
            pr_event("synchronize", &pr, Some("abcdef0")),
            "github:pr:synchronize:acme/widgets#42:abcdef0"
        );
        assert_eq!(pr_opened(&pr), "github:pr:opened:acme/widgets#42");
        assert_eq!(pr_merged(&pr), "github:pr:merged:acme/widgets#42");
        assert_ne!(pr_merged(&pr), pr_event("closed", &pr, None));
        assert_eq!(
            pr_synchronize(&pr, "7fc06122f3aa1b4ed6cdee04b40dabf01dadbeef"),
            "github:pr:synchronize:acme/widgets#42:7fc06122f3aa1b4ed6cdee04b40dabf01dadbeef"
        );
    }

    /// The collision the format exists to remove: one number, two repositories,
    /// and the ids must not be equal.
    #[test]
    fn the_same_number_in_two_repositories_gives_two_ids() {
        for id in [
            pr_opened(&subject("widgets", 607)),
            pr_merged(&subject("widgets", 607)),
            pr_event("closed", &subject("widgets", 607), None),
            merge_conflict(&subject("widgets", 607), "abcdef0"),
        ] {
            let other = id.replace("acme/widgets", "acme/gadgets");
            assert_ne!(id, other);
        }

        assert_ne!(
            pr_opened(&subject("widgets", 607)),
            pr_opened(&subject("gadgets", 607)),
        );
    }

    fn check(repo: &str, head_sha: &str, app_id: u64, name: &str, run_id: u64) -> String {
        check_run(&CheckRunKey {
            owner: "acme",
            repo,
            head_sha,
            app_id,
            name,
            run_id,
        })
    }

    #[test]
    fn check_formats() {
        assert_eq!(
            check("widgets", "abcdef0", 15368, "review-gate", 1),
            "github:cr:acme/widgets:abcdef0:15368:review-gate"
        );
        assert_eq!(check("widgets", "", 15368, "review-gate", 1), "github:cr:1");
        assert!(is_check_run("github:cr:1"));
        assert!(!is_check_run("github:cs:2"));
        assert_eq!(check_suite(2), "github:cs:2");
    }

    /// A rerun gets a new run id on the same commit and must collapse; the same
    /// check on the next commit, another check, or another App's check of the
    /// same name must not.
    #[test]
    fn a_check_run_id_names_the_check_and_commit_not_the_run() {
        let first = check("widgets", "abcdef0", 15368, "review-gate", 1);
        assert_eq!(first, check("widgets", "abcdef0", 15368, "review-gate", 2));
        assert_ne!(first, check("widgets", "1234567", 15368, "review-gate", 3));
        assert_ne!(first, check("widgets", "abcdef0", 15368, "build", 1));
        assert_ne!(first, check("widgets", "abcdef0", 9426, "review-gate", 1));
        assert_ne!(first, check("gadgets", "abcdef0", 15368, "review-gate", 1));
    }

    #[test]
    fn merge_conflict_formats() {
        let pr = subject("widgets", 42);
        assert_eq!(
            merge_conflict(&pr, "abcdef0"),
            "github:conflict:acme/widgets#42:abcdef0"
        );
        assert_eq!(merge_conflict(&pr, ""), "github:conflict:acme/widgets#42");
    }

    #[test]
    fn aliases_include_legacy_comment_ids() {
        assert_eq!(
            aliases("github:ic:42"),
            vec!["github:ic:42".to_string(), "42".to_string()]
        );
        assert_eq!(
            aliases("github:rc:99"),
            vec!["github:rc:99".to_string(), "99".to_string()]
        );
    }

    #[test]
    fn comment_target_parses_issue_and_review_ids() {
        assert!(matches!(
            comment_target_from_id("github:ic:42"),
            Some(CommentTarget::Issue(42))
        ));
        assert!(matches!(
            comment_target_from_id("github:rc:99"),
            Some(CommentTarget::Review(99))
        ));
        assert!(comment_target_from_id("github:pr:opened:7").is_none());
        assert!(comment_target_from_id("github:ic:abc").is_none());
        assert!(comment_target_from_id("nonsense").is_none());
    }

    #[test]
    fn an_edit_aliases_onto_the_claim_for_the_same_field_value() {
        let digest = edit_digest("body", "Plan: 1 to add");
        let edited = pr_edited(&subject("widgets", 7), &digest);

        assert!(is_edited(&edited));
        assert_eq!(
            aliases(&edited),
            vec![edited.clone(), pr_edit("acme", "widgets", &digest)]
        );
    }

    #[test]
    fn an_edited_comment_aliases_onto_the_claim_for_its_body_and_is_a_reaction_target() {
        let digest = edit_digest("comment", "Plan: 1 to add");
        let edited = issue_comment_edited(&subject("widgets", 7), 42, &digest);

        assert_eq!(
            aliases(&edited),
            vec![
                edited.clone(),
                issue_comment_edit("acme", "widgets", &digest)
            ]
        );
        assert!(matches!(
            comment_target_from_id(&edited),
            Some(CommentTarget::Issue(42))
        ));
    }

    #[test]
    fn an_edit_digest_ignores_line_endings_but_not_the_field() {
        assert_eq!(edit_digest("body", "a\r\nb"), edit_digest("body", "a\nb"));
        assert_ne!(edit_digest("body", "x"), edit_digest("title", "x"));
    }

    /// A PR-level id is never aliased onto the number-only string, in either
    /// shape — the current one because it has no number-only tail, the legacy
    /// one because handing that string back is the collision itself.
    #[test]
    fn aliases_skip_new_only_namespaces() {
        assert_eq!(
            aliases(&pr_opened(&subject("widgets", 7))),
            vec!["github:pr:opened:acme/widgets#7".to_string()]
        );
        assert_eq!(
            aliases("github:pr:opened:7"),
            vec!["github:pr:opened:7".to_string()]
        );
        assert_eq!(aliases("github:rv:5"), vec!["github:rv:5".to_string()]);
        assert_eq!(aliases("github:cr:8"), vec!["github:cr:8".to_string()]);
        assert_eq!(aliases("github:cs:9"), vec!["github:cs:9".to_string()]);
    }

    #[test]
    fn push_format() {
        assert_eq!(
            push("acme", "widgets", "be1d882"),
            "github:push:acme/widgets:be1d882"
        );
    }

    /// The claim the sandbox files carries no PR number, so the `synchronize`
    /// id has to drop its own to reach the claim.
    #[test]
    fn a_synchronize_id_aliases_onto_the_push_claim_for_its_sha() {
        assert_eq!(
            aliases(&pr_synchronize(&subject("widgets", 42), "be1d882")),
            vec![
                "github:pr:synchronize:acme/widgets#42:be1d882".to_string(),
                "github:push:acme/widgets:be1d882".to_string(),
            ]
        );
    }

    /// The alias names the repository the event happened in, so a second
    /// repository's push of the same sha is a different claim.
    #[test]
    fn the_push_alias_keeps_the_repository() {
        let acme = aliases(&pr_synchronize(&subject("widgets", 42), "deadbee"));
        let other = aliases("github:pr:synchronize:other/widgets#42:deadbee");
        assert_ne!(acme[1], other[1]);
    }

    /// GitHub sends `before`/`after` empty on a force-push to an unknown state;
    /// `pr_event` then writes no sha, and there is no claim to reach.
    #[test]
    fn a_synchronize_id_without_a_sha_has_no_push_alias() {
        assert_eq!(
            aliases("github:pr:synchronize:acme/widgets#42"),
            vec!["github:pr:synchronize:acme/widgets#42".to_string()]
        );
    }
}
