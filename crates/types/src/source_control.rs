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

/// An account on a source control host that owns repositories: an
/// organization or a user. Written `<provider>:<host>/<owner>`, or as a bare
/// GitHub owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceControlOwner {
    pub provider: SourceControlProviderKind,
    /// Lowercase.
    pub host: String,
    pub owner: String,
}

impl SourceControlOwner {
    pub fn parse(entry: &str) -> Result<Self, String> {
        let entry = entry.trim();
        let Some((provider, rest)) = entry.split_once(':') else {
            if entry.is_empty() || entry.contains('/') {
                return Err(format!("`{entry}` is not an owner"));
            }
            return Ok(Self {
                provider: SourceControlProviderKind::Github,
                host: GITHUB_HOST.to_string(),
                owner: entry.to_string(),
            });
        };
        let provider = provider
            .parse::<SourceControlProviderKind>()
            .map_err(|_| format!("`{entry}` names no known provider"))?;
        match rest.split_once('/') {
            Some((host, owner))
                if !host.is_empty() && !owner.is_empty() && !owner.contains('/') =>
            {
                Ok(Self {
                    provider,
                    host: host.to_ascii_lowercase(),
                    owner: owner.to_string(),
                })
            }
            _ => Err(format!("`{entry}` is not `<provider>:<host>/<owner>`")),
        }
    }

    /// The owner as a repository with no name, which a driver's credential
    /// lookup reads as the whole account.
    pub fn as_repo(&self) -> SourceControlRepo {
        SourceControlRepo::new(self.provider, &self.host, &self.owner, "")
    }

    /// Whether `repo` is on this owner's host and under it.
    pub fn owns(&self, repo: &SourceControlRepo) -> bool {
        repo.provider() == self.provider
            && repo.host().eq_ignore_ascii_case(&self.host)
            && repo.owner().eq_ignore_ascii_case(&self.owner)
    }
}

impl std::fmt::Display for SourceControlOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}/{}", self.provider, self.host, self.owner)
    }
}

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

impl SourceControlAccount {
    /// The `provider_tokens.provider` a person's connection to this account is
    /// stored under, which an inbound login is looked up by.
    pub fn identity_key(&self) -> String {
        match self {
            Self::Github { .. } => SourceControlProviderKind::Github.as_str().to_string(),
            Self::Forgejo { host } => format!("forgejo:{host}"),
            Self::Gitlab => SourceControlProviderKind::Gitlab.as_str().to_string(),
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
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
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

    /// The repository it was opened in.
    pub fn source_control_repo(&self) -> SourceControlRepo {
        SourceControlRepo::new(self.provider, &self.host, &self.owner, &self.repo)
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
    /// The pull request page can delete a merged head branch.
    pub delete_branch: bool,
    /// An inline review comment can span several lines.
    pub range_comments: bool,
    /// Reviewer candidates can be searched past the first page.
    pub reviewer_search: bool,
    /// The host keeps Markdown and HTML pages with a pull request.
    pub artifacts: bool,
}

/// How a provider's remote URLs name a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteShape {
    /// One host, also reached as `git@{host}:`; the path is exactly
    /// `owner/name`.
    FixedHost(&'static str),
    /// Any host, its non-default port kept; the namespace may nest, so the
    /// last path segment is the name and everything before it the owner.
    AnyHost,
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
    pub remote: RemoteShape,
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

    /// The repository `remote_url` names, `None` when it is not a remote of
    /// this kind's shape. Accepts `http(s)://` and `git@host:` forms.
    pub fn parse_remote(&self, remote_url: &str) -> Option<SourceControlRepo> {
        let trimmed = remote_url.trim().trim_end_matches('/');
        let (host, path) = if let Some(rest) = trimmed.strip_prefix("git@") {
            let (host, path) = rest.split_once(':')?;
            (host.to_string(), path.to_string())
        } else {
            let parsed = url::Url::parse(trimmed).ok()?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return None;
            }
            // The authority, not the host: an instance on `:3000` is addressed,
            // and its credential keyed, with the port. A scheme's default port
            // is `None` here, so `:443` never appears.
            let host = match parsed.port() {
                Some(port) => format!("{}:{port}", parsed.host_str()?),
                None => parsed.host_str()?.to_string(),
            };
            (host, parsed.path().trim_start_matches('/').to_string())
        };
        let path = path.trim_end_matches(".git").trim_end_matches('/');
        let (host, owner, name) = match self.remote {
            RemoteShape::FixedHost(fixed) => {
                if !host.eq_ignore_ascii_case(fixed) {
                    return None;
                }
                let mut segments = path.split('/');
                let owner = segments.next()?;
                let name = segments.next()?;
                if segments.next().is_some() {
                    return None;
                }
                (fixed.to_string(), owner, name)
            }
            RemoteShape::AnyHost => {
                let (owner, name) = path.rsplit_once('/')?;
                (host, owner, name)
            }
        };
        let (owner, name) = (owner.trim(), name.trim());
        if host.is_empty() || owner.is_empty() || name.is_empty() {
            return None;
        }
        Some(SourceControlRepo::new(self.kind, host, owner, name))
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

/// A write the API and git proxies refuse unless a Workspace grant, or the
/// run-as user's defaults, name it. Spelled in a grant as [`Self::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PolicyCapability {
    /// A review that approves.
    Approve,
    /// Merging a pull request, now or once its checks pass.
    Merge,
    /// Pushing a ref under `refs/tags/`.
    PushTags,
    /// Pushing the default branch, `main` or `master`.
    PushDefaultBranch,
}

impl PolicyCapability {
    /// The name a grant spells it with.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Merge => "merge",
            Self::PushTags => "pushTags",
            Self::PushDefaultBranch => "pushDefaultBranch",
        }
    }

    /// The `rule` a refusal for lacking it logs.
    pub fn rule(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Merge => "merge",
            Self::PushTags => "push_tags",
            Self::PushDefaultBranch => "push_default_branch",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owner_is_a_bare_github_owner_or_a_provider_host_and_owner() {
        let forgejo = SourceControlOwner::parse("forgejo:Git.Example.com/acme").unwrap();
        assert_eq!(forgejo.host, "git.example.com");
        assert_eq!(forgejo.to_string(), "forgejo:git.example.com/acme");
        assert!(forgejo.owns(&SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            "git.example.com",
            "Acme",
            "api"
        )));
        assert_eq!(
            SourceControlOwner::parse("acme").unwrap().to_string(),
            "github:github.com/acme"
        );
        for bad in ["forgejo:git.example.com", "svn:host/acme", "a/b", ""] {
            assert!(SourceControlOwner::parse(bad).is_err(), "{bad}");
        }
    }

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
                delete_branch: false,
                range_comments: false,
                reviewer_search: false,
                artifacts: false,
            },
            remote: RemoteShape::AnyHost,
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
