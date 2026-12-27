//! The `policy` facet: which API writes a sandbox may send to one host, over
//! the repositories and capabilities its Workspace writes with.

use std::collections::{BTreeSet, HashMap, HashSet};

use moatless_types::source_control::{GITHUB_HOST, PolicyCapability, SourceControlRepo};

/// Branches counted as a repository's default whatever its registered one,
/// since no lookup confirms the registered value is current.
const ALWAYS_DEFAULT: [&str; 2] = ["main", "master"];

/// Why a request falls outside the policy. `rule` is the stable name the log
/// line carries; `message` is returned to the caller under `enforce`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub rule: &'static str,
    pub message: String,
}

impl Refusal {
    pub fn new(rule: &'static str, message: impl Into<String>) -> Self {
        Self {
            rule,
            message: message.into(),
        }
    }

    /// `owner/name` on `host` is not one of the Workspace's repositories.
    pub fn repo_scope(host: &str, owner: &str, name: &str) -> Self {
        // `githubPolicy.extraRepos` places github.com repositories only.
        let extra = if host.eq_ignore_ascii_case(GITHUB_HOST) {
            "add it to `githubPolicy.extraRepos` in its `workspaces` entry, "
        } else {
            ""
        };
        Self::new(
            "repo_scope",
            format!(
                "{owner}/{name} is not one of this workspace's repositories: place it in the \
                 workspace, {extra}or add `{host}/{owner}` to GITHUB_PROXY_POLICY_ORGS"
            ),
        )
    }
}

/// The key a repository is held under: `host/owner/name`, lowercased.
///
/// arch-allow(port-admission): the key `PolicyScope::place` and `allows` take, built the same way by every caller.
pub fn repo_key(host: &str, owner: &str, name: &str) -> String {
    format!("{host}/{owner}/{name}").to_ascii_lowercase()
}

/// The repositories a Workspace writes to, on any host, and the capabilities
/// its grant and the request's run-as user add.
#[derive(Debug, Default)]
pub struct PolicyScope {
    /// [`repo_key`] to the branches counted as its default.
    repos: HashMap<String, BTreeSet<String>>,
    /// `host/owner`, lowercased, whose every repository may be written to.
    orgs: HashSet<String>,
    capabilities: HashSet<PolicyCapability>,
}

impl PolicyScope {
    /// Admit the repository at `key` ([`repo_key`]), counting
    /// `default_branch` as its default.
    pub fn place(&mut self, key: &str, default_branch: Option<&str>) {
        let defaults = self.repos.entry(key.to_ascii_lowercase()).or_default();
        defaults.extend(default_branch.map(str::to_string));
    }

    /// Admit every repository of `org`, written `host/owner`.
    pub fn open_org(&mut self, org: &str) {
        self.orgs.insert(org.to_ascii_lowercase());
    }

    pub fn grant(&mut self, capabilities: impl IntoIterator<Item = PolicyCapability>) {
        self.capabilities.extend(capabilities);
    }

    /// Whether `key` ([`repo_key`]) may be written to.
    pub fn allows(&self, key: &str) -> bool {
        let key = key.to_ascii_lowercase();
        self.repos.contains_key(&key)
            || key
                .rsplit_once('/')
                .is_some_and(|(org, _)| self.orgs.contains(org))
    }

    /// [`Self::allows`] for `repo`.
    pub fn allows_repo(&self, repo: &SourceControlRepo) -> bool {
        self.allows(&repo_key(repo.host(), repo.owner(), repo.name()))
    }

    pub fn has(&self, capability: PolicyCapability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// `Ok` when the scope holds `capability`, else the refusal naming `what`
    /// needs it.
    pub fn require(&self, capability: PolicyCapability, what: &str) -> Result<(), Refusal> {
        if self.has(capability) {
            return Ok(());
        }
        Err(Refusal::new(
            capability.rule(),
            format!(
                "{what} needs the `{}` capability in `githubPolicy.capabilities` of this \
                 workspace's `workspaces` entry",
                capability.as_str()
            ),
        ))
    }

    /// Whether `branch` counts as the default branch of `key`. A repository
    /// reached only through an org has no registered default, so only `main`
    /// and `master` count there.
    pub fn is_default_branch(&self, key: &str, branch: &str) -> bool {
        ALWAYS_DEFAULT.contains(&branch)
            || self
                .repos
                .get(&key.to_ascii_lowercase())
                .is_some_and(|defaults| defaults.contains(branch))
    }
}

/// A pull request write the pull request API sends through a driver's
/// `pull_requests` facet, which [`SourceControlPolicy::pull_request_write`] spells
/// as the REST request the provider would receive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestApiWrite {
    Create,
    Edit(u64),
    Comment(u64),
    /// A threaded reply to review comment `comment` on pull request `number`.
    Reply {
        number: u64,
        comment: u64,
    },
}

/// What a GraphQL request does, as [`SourceControlPolicy::read_graphql`] reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphqlOperations {
    /// The root field of every mutation in the document.
    pub mutations: Vec<String>,
    /// Whether it holds anything but queries.
    pub writes: bool,
    /// The id of every node its mutations write to, each once; `None` when a
    /// mutation's cannot be read.
    pub nodes: Option<Vec<String>>,
    /// Whether it reads the provider's public schema and nothing else.
    pub schema_only: bool,
}

/// The `policy` facet: one provider's rule table over a [`PolicyScope`].
///
/// A read is never passed in. An unknown write, an unreadable body or a path
/// outside the table is refused, never allowed.
///
/// arch-allow(port-admission): consumers reach it through a `SourceControlDriver` field, not by name.
pub trait SourceControlPolicy: Send + Sync {
    /// Whether [`Self::check_rest`] reads the body of this write.
    fn rest_needs_body(&self, method: &str, path: &str) -> bool;

    /// A REST write's refusal, if any. `path` is the provider's own API path,
    /// normalised and without its query; `body` is present when
    /// [`Self::rest_needs_body`] asked for it.
    fn check_rest(
        &self,
        scope: &PolicyScope,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(), Refusal>;

    /// The method and path `write` on `repo` is sent as, for
    /// [`Self::check_rest`].
    fn pull_request_write(
        &self,
        repo: &SourceControlRepo,
        write: PullRequestApiWrite,
    ) -> (&'static str, String);

    /// What a GraphQL request does. Refused unless the provider serves
    /// GraphQL.
    fn read_graphql(&self, _body: &[u8]) -> Result<GraphqlOperations, Refusal> {
        Err(no_graphql())
    }

    /// A GraphQL request's refusal, if any. `scope` is `None` only for a
    /// request [`Self::read_graphql`] found no write in. Refused unless the
    /// provider serves GraphQL.
    fn check_graphql(&self, _scope: Option<&PolicyScope>, _body: &[u8]) -> Result<(), Refusal> {
        Err(no_graphql())
    }
}

fn no_graphql() -> Refusal {
    Refusal::new("graphql", "This provider's API proxy forwards no GraphQL")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> PolicyScope {
        let mut scope = PolicyScope::default();
        scope.place("github.com/soaplabs/moatless", Some("develop"));
        scope.place("github.com/soaplabs/extra", None);
        scope.open_org("git.example.com/config-dev");
        scope
    }

    #[test]
    fn a_placed_repository_or_an_open_org_is_writable_and_others_are_not() {
        let scope = scope();
        assert!(scope.allows("github.com/SoapLabs/Moatless"));
        assert!(scope.allows("github.com/soaplabs/extra"));
        assert!(scope.allows("git.example.com/Config-Dev/any"));
        assert!(!scope.allows("github.com/soaplabs/other"));
        assert!(!scope.allows("gitlab.com/soaplabs/moatless"));
        assert!(!scope.allows("git.example.com/config-prod/any"));
    }

    #[test]
    fn main_master_and_the_registered_default_count_as_default() {
        let scope = scope();
        let key = "github.com/soaplabs/moatless";
        assert!(scope.is_default_branch(key, "develop"));
        assert!(scope.is_default_branch(key, "main"));
        assert!(scope.is_default_branch("github.com/soaplabs/extra", "master"));
        assert!(!scope.is_default_branch("github.com/soaplabs/extra", "develop"));
        assert!(!scope.is_default_branch(key, "feature/x"));
    }

    #[test]
    fn a_missing_capability_is_refused_under_its_rule() {
        let mut scope = scope();
        let refused = scope
            .require(PolicyCapability::Merge, "a merge")
            .unwrap_err();
        assert_eq!(refused.rule, "merge");
        scope.grant([PolicyCapability::Merge]);
        assert_eq!(scope.require(PolicyCapability::Merge, "a merge"), Ok(()));
    }
}
