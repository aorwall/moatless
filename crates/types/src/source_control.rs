//! Source control providers: the hosting services a Repository lives on, the
//! repositories and accounts they serve, and what each kind can do.
//!
//! Only the driver crates (`crates/source-control-*`) and `server::compose`
//! branch on a [`SourceControlProviderKind`]; everything else reads a
//! [`Definition`] or calls a driver's facets.

crate::string_enum!(
    /// Source control provider kind. The strings are stored in
    /// `repositories.provider` and `provider_tokens`.
    SourceControlProviderKind [Hash] {
        Github => "github",
        Gitlab => "gitlab",
        Forgejo => "forgejo",
    }
);

/// The one host GitHub serves, which no other provider here is fixed to.
pub const GITHUB_HOST: &str = "github.com";

/// The GitLab instance a pod reaches through the git proxy without placing a
/// repository on it.
pub const GITLAB_HOST: &str = "gitlab.com";

/// The account or instance whose credential is requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceControlAccount {
    /// `repository` is the name within `owner` the credential is used for;
    /// `None` asks for the whole account, which a capped identity is refused.
    Github {
        owner: String,
        repository: Option<String>,
    },
    Forgejo {
        host: String,
    },
    Gitlab,
}

impl SourceControlAccount {
    pub fn provider(&self) -> SourceControlProviderKind {
        match self {
            Self::Github { .. } => SourceControlProviderKind::Github,
            Self::Forgejo { .. } => SourceControlProviderKind::Forgejo,
            Self::Gitlab => SourceControlProviderKind::Gitlab,
        }
    }
}

impl std::fmt::Display for SourceControlAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Github { owner, .. } => write!(f, "github account {owner}"),
            Self::Forgejo { host } => write!(f, "forgejo instance {host}"),
            Self::Gitlab => f.write_str("gitlab"),
        }
    }
}

/// A repository's identity on a source control provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceControlRepo {
    provider: SourceControlProviderKind,
    owner: String,
    name: String,
    host: String,
}

impl SourceControlRepo {
    /// An identity whose fields the caller already holds.
    pub fn new(
        provider: SourceControlProviderKind,
        host: impl Into<String>,
        owner: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            host: host.into(),
            owner: owner.into(),
            name: name.into(),
        }
    }

    /// A GitHub repository whose owner and name a caller already holds — a
    /// webhook subject, say, where there is no remote URL to parse.
    pub fn github(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(SourceControlProviderKind::Github, GITHUB_HOST, owner, name)
    }

    pub fn provider(&self) -> SourceControlProviderKind {
        self.provider
    }

    /// The account or instance used to resolve this repository's credential,
    /// for a caller that holds the token issuer rather than a driver.
    pub fn credential_account(&self) -> SourceControlAccount {
        match self.provider {
            SourceControlProviderKind::Github => SourceControlAccount::Github {
                owner: self.owner.clone(),
                repository: Some(self.name.clone()),
            },
            SourceControlProviderKind::Forgejo => SourceControlAccount::Forgejo {
                host: self.host.clone(),
            },
            SourceControlProviderKind::Gitlab => SourceControlAccount::Gitlab,
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The host to address this repository on, with a non-default port. Always
    /// [`GITHUB_HOST`] for GitHub, and whatever the remote URL named for a
    /// self-hostable provider.
    pub fn host(&self) -> &str {
        &self.host
    }
}

impl std::fmt::Display for SourceControlRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// One pull request, named the way T3's `ChangeRequestLink` names it.
///
/// arch-allow(floor-type-admission): t3code and the GitHub PR adapter read it
/// unnamed, as what `parse_pull_request_key` returns.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PullRequestRef {
    pub provider: SourceControlProviderKind,
    /// Lower case, with a non-default port.
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

impl PullRequestRef {
    /// `owner/repo`.
    pub fn repository(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

/// What a provider calls a pull request, for text a person reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Terminology {
    pub short_label: &'static str,
    pub singular: &'static str,
    pub plural: &'static str,
}

/// What a provider's pull requests support, so callers hide what is missing
/// rather than fail on it. Field names follow T3's provider definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent capability flags, read one at a time"
)]
pub struct Capabilities {
    /// A reply can be posted inside a review thread.
    pub reply_in_thread: bool,
    pub resolve_thread: bool,
    /// Draft pull requests, and marking one ready.
    pub draft: bool,
    pub stacks: bool,
    /// Pull requests can be searched across repositories in one call.
    pub search: bool,
    /// CI reports as check runs with annotations, not only commit statuses.
    pub check_runs: bool,
    pub auto_merge: bool,
    /// A request-changes review is refused without a summary.
    pub review_summary_required_on_request_changes: bool,
    /// The host serves its CI runs, jobs and logs over REST.
    pub actions_api: bool,
}

/// A provider kind's fixed facts: names, URL shapes and capabilities.
///
/// A driver instance holds its kind's baseline narrowed to its host's version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub kind: SourceControlProviderKind,
    pub label: &'static str,
    /// The path segment before a pull request's number: `pull` or `pulls`.
    pub pull_request_segment: &'static str,
    pub terminology: Terminology,
    pub capabilities: Capabilities,
}

impl Definition {
    /// The browser URL of `pull_request`.
    pub fn pull_request_url(&self, pull_request: &PullRequestRef) -> String {
        format!(
            "https://{}/{}/{}/{}/{}",
            pull_request.host,
            pull_request.owner,
            pull_request.repo,
            self.pull_request_segment,
            pull_request.number
        )
    }

    /// The pull request an `https` browser URL names, or `None` for any other
    /// URL. Ignores a query, a fragment and a trailing sub-page.
    pub fn parse_pull_request_url(&self, url: &str) -> Option<PullRequestRef> {
        let rest = url.strip_prefix("https://")?;
        let rest = rest.split(['?', '#']).next()?;
        let mut segments = rest.split('/');
        let host = segments.next().filter(|h| !h.is_empty())?;
        let owner = segments.next().filter(|s| !s.is_empty())?;
        let repo = segments.next().filter(|s| !s.is_empty())?;
        if segments.next()? != self.pull_request_segment {
            return None;
        }
        let number = segments.next()?.parse().ok()?;
        Some(PullRequestRef {
            provider: self.kind,
            host: host.to_ascii_lowercase(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(segment: &'static str) -> Definition {
        Definition {
            kind: SourceControlProviderKind::Forgejo,
            label: "Forgejo",
            pull_request_segment: segment,
            terminology: Terminology {
                short_label: "PR",
                singular: "pull request",
                plural: "pull requests",
            },
            capabilities: Capabilities {
                reply_in_thread: false,
                resolve_thread: false,
                draft: false,
                stacks: false,
                search: false,
                check_runs: false,
                auto_merge: true,
                review_summary_required_on_request_changes: true,
                actions_api: false,
            },
        }
    }

    #[test]
    fn a_built_url_parses_back_with_its_port() {
        let definition = definition("pulls");
        let pr = PullRequestRef {
            provider: SourceControlProviderKind::Forgejo,
            host: "git.example.com:3000".into(),
            owner: "acme".into(),
            repo: "api".into(),
            number: 42,
        };
        let url = definition.pull_request_url(&pr);
        assert_eq!(url, "https://git.example.com:3000/acme/api/pulls/42");
        assert_eq!(definition.parse_pull_request_url(&url), Some(pr));
        assert_eq!(
            definition
                .parse_pull_request_url("https://Git.Example.com:3000/acme/api/pulls/42/files?x#y")
                .map(|pr| pr.host),
            Some("git.example.com:3000".into())
        );
    }

    #[test]
    fn another_kinds_segment_is_not_a_pull_request() {
        assert_eq!(
            definition("pulls").parse_pull_request_url("https://github.com/acme/api/pull/42"),
            None
        );
        assert_eq!(
            definition("pull").parse_pull_request_url("http://github.com/acme/api/pull/42"),
            None
        );
    }
}
