//! The [`PolicyScope`] a Workspace writes with: its placed repositories, its
//! grant's `githubPolicy`, and what the request's run-as user adds.

use moatless_core::workspace_sync::GitHubPolicyDefaults;
use moatless_ports::source_control::{PolicyScope, repo_key};
use moatless_workspace_types::config::GitHubPolicy;
use moatless_workspace_types::repository::{GITHUB_HOST, Repository};

/// `placed` are the Workspace's repositories, `grant` its `githubPolicy`,
/// and `run_as` the user the request is made as. A grant's `extraRepos` are
/// GitHub's; an org in `defaults` names its host.
pub(crate) fn build<'a>(
    placed: impl IntoIterator<Item = &'a Repository>,
    grant: Option<&GitHubPolicy>,
    defaults: &GitHubPolicyDefaults,
    run_as: &str,
) -> PolicyScope {
    let mut scope = PolicyScope::default();
    for org in &defaults.orgs {
        scope.open_org(org);
    }
    scope.grant(defaults.run_as_capabilities(run_as).iter().copied());
    for repository in placed {
        if let Some(repo) = repository
            .remote
            .as_ref()
            .and_then(|r| r.host_repo.as_ref())
        {
            scope.place(
                &repo_key(repo.host(), repo.owner(), repo.name()),
                repository.default_branch.as_deref(),
            );
        }
    }
    if let Some(grant) = grant {
        for slug in &grant.extra_repos {
            if let Some((owner, name)) = slug.split_once('/') {
                scope.place(&repo_key(GITHUB_HOST, owner, name), None);
            }
        }
        scope.grant(grant.capabilities.iter().copied());
    }
    scope
}

#[cfg(test)]
mod tests {
    use moatless_core::workspace_sync::GitHubPolicyDefaults;
    use moatless_types::source_control::PolicyCapability;

    use crate::source_control_policy::test_support::scope;

    #[test]
    fn a_placed_or_extra_repository_is_writable_and_others_are_not() {
        let scope = scope(&[]);
        assert!(scope.allows("github.com/soaplabs/moatless"));
        assert!(scope.allows("github.com/SoapLabs/Moatless"));
        assert!(scope.allows("github.com/soaplabs/extra"));
        assert!(!scope.allows("github.com/soaplabs/other"));
        assert!(!scope.allows("gitlab.com/soaplabs/moatless"));
    }

    #[test]
    fn an_org_opens_its_repositories_and_the_run_as_user_adds_capabilities() {
        let defaults = GitHubPolicyDefaults::parse(
            Some("github.com/soaplabs,git.example.com/config-dev"),
            Some(r#"{"bot":["approve"]}"#),
        )
        .unwrap();
        let bot = super::build([], None, &defaults, "bot");
        assert!(bot.allows("github.com/SoapLabs/any-repo"));
        assert!(bot.allows("git.example.com/config-dev/config-juni"));
        assert!(!bot.allows("github.com/other/any-repo"));
        assert!(!bot.allows("git.example.com/config-prod/config-juni"));
        assert!(bot.has(PolicyCapability::Approve));
        assert!(bot.is_default_branch("github.com/soaplabs/any-repo", "main"));
        let person = super::build([], None, &defaults, "person");
        assert!(!person.has(PolicyCapability::Approve));
    }

    #[test]
    fn main_master_and_the_registered_default_count_as_default() {
        let scope = scope(&[]);
        let key = "github.com/soaplabs/moatless";
        assert!(scope.is_default_branch(key, "develop"));
        assert!(scope.is_default_branch(key, "main"));
        assert!(scope.is_default_branch("github.com/soaplabs/extra", "master"));
        assert!(!scope.is_default_branch("github.com/soaplabs/extra", "develop"));
        assert!(!scope.is_default_branch(key, "feature/x"));
    }
}
