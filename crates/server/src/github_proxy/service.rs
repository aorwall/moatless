//! Deciding which GitHub host a proxied request reaches, and with whose token.

use moatless_types::workspace::WorkspaceId;
use std::sync::Arc;

use moatless_access::{Operation, SourceControlProxy};
use moatless_adapter_github_pr::PullRequestCredits;
use moatless_loops::bindings::own_events::OwnEvents;
use moatless_ports::identity::{AppWriteToken, GitHostTokenError, GitHostTokenIssuer};
use moatless_sandbox_control::secrets::{resolve_task_actor, resolve_task_github_token};
use moatless_types::access_control::Actor;
use moatless_types::http::HttpStreamTimeouts;
use moatless_workspace_ports::WorkspaceResolver;
use moatless_workspace_types::repository::{
    Repository, SourceControlProviderKind, SourceControlRepo,
};
use tracing::{debug, warn};

use crate::proxy::caller::{CallerError, SandboxCallers, SandboxScope};
use crate::source_control_policy::WorkspacePolicy;
use moatless_ports::source_control::SourceControlPolicy;

/// GitHub's release-asset upload host, which `gh release upload` posts to.
pub const GITHUB_UPLOADS_BASE: &str = "https://uploads.github.com";

/// How many nodes GitHub reads in one `nodes(ids:)` query.
const NODE_LOOKUP_LIMIT: usize = 100;

/// The GitHub host a proxied request is for: the first segment after
/// `/github/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubUpstream {
    /// REST and GraphQL.
    Api,
    Uploads,
}

impl GitHubUpstream {
    /// The upstream a path segment names, or `None` for one this proxy does not
    /// forward to, so a pod cannot steer the token to a host of its choosing.
    pub fn named(segment: &str) -> Option<Self> {
        match segment {
            "api" => Some(Self::Api),
            "uploads" => Some(Self::Uploads),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GitHubProxyError {
    /// Every rejection of the caller's own task token.
    #[error("{0}")]
    Unauthorized(String),
    /// The sandbox resolved, but its identity holds no GitHub token. Returned
    /// to `gh`, which prints it, so it names what to connect.
    #[error("{0}")]
    NoGitHubIdentity(String),
    /// A store or the upstream failed; the caller's request may succeed later.
    #[error("{0}")]
    Upstream(String),
}

/// Resolves a proxied GitHub API request to an upstream URL and a token.
pub struct GitHubProxy {
    callers: Arc<SandboxCallers>,
    workspaces: Arc<dyn WorkspaceResolver>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    /// [`GitHubUpstream::Api`]'s root, without a trailing `/`.
    api_base: String,
    /// [`GitHubUpstream::Uploads`]'s root, without a trailing `/`.
    uploads_base: String,
    /// Decides which writes a sandbox may send, under GitHub's `rules`.
    pub(crate) policy: Arc<WorkspacePolicy>,
    pub(crate) rules: Arc<dyn SourceControlPolicy>,
    pub(crate) http: reqwest::Client,
    /// Host suffixes [`Self::fetch_actions_download`] will fetch.
    pub(crate) actions_storage_hosts: Vec<String>,
    /// The one scheme it will fetch them over: `https` outside tests.
    pub(crate) actions_storage_scheme: &'static str,
    /// Where a write's [`made`](super::made) is recorded; `None` records nothing.
    pub(crate) own_events: Option<Arc<OwnEvents>>,
    /// Where each request's Task access decision is logged; `None` logs none.
    access: Option<Arc<crate::sandbox_access::SandboxAccesses>>,
}

/// Storage hosts an Actions download may redirect to, matched as a host suffix.
pub(crate) const ACTIONS_STORAGE_HOSTS: [&str; 2] =
    ["blob.core.windows.net", "actions.githubusercontent.com"];

/// Idle, not total: a release asset streams for as long as it is big.
///
/// Redirects are never followed by the client, so the token only goes to the
/// two hosts [`GitHubUpstream`] names; the one redirect worth following, an
/// Actions download's, is fetched with no token by
/// [`GitHubProxy::fetch_actions_download`].
#[expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    reason = "sets the timeouts `Config::http` holds, and fails as `Client::new` would"
)]
fn http_client(timeouts: HttpStreamTimeouts) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(timeouts.connect)
        .read_timeout(timeouts.idle)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(moatless_core::USER_AGENT)
        .build()
        .expect("the TLS backend initialises")
}

impl GitHubProxy {
    #[expect(
        clippy::too_many_arguments,
        reason = "one port per lookup a proxied request makes"
    )]
    pub(crate) fn new(
        callers: Arc<SandboxCallers>,
        workspaces: Arc<dyn WorkspaceResolver>,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
        api_base: &str,
        uploads_base: &str,
        policy: Arc<WorkspacePolicy>,
        rules: Arc<dyn SourceControlPolicy>,
        timeouts: HttpStreamTimeouts,
    ) -> Self {
        Self {
            callers,
            workspaces,
            git_host_tokens,
            api_base: api_base.trim_end_matches('/').to_string(),
            uploads_base: uploads_base.trim_end_matches('/').to_string(),
            policy,
            rules,
            http: http_client(timeouts),
            actions_storage_hosts: ACTIONS_STORAGE_HOSTS.map(String::from).to_vec(),
            actions_storage_scheme: "https",
            own_events: None,
            access: None,
        }
    }

    /// Log each request's Task access decision through `access`.
    pub(crate) fn with_access(
        mut self,
        access: Option<Arc<crate::sandbox_access::SandboxAccesses>>,
    ) -> Self {
        self.access = access;
        self
    }

    /// Fetch, with no credential, the storage an Actions log or artifact `GET`
    /// redirected to, which a sealed zone's pod cannot resolve; `None` when
    /// `response` is no such redirect or leaves [`Self::actions_storage_hosts`].
    pub(crate) async fn fetch_actions_download(
        &self,
        path_and_query: &str,
        response: &reqwest::Response,
    ) -> Option<Result<reqwest::Response, reqwest::Error>> {
        if !response.status().is_redirection() || !reads_actions_download(path_and_query) {
            return None;
        }
        let location = response.headers().get(reqwest::header::LOCATION)?;
        let url = reqwest::Url::parse(location.to_str().ok()?).ok()?;
        let host = url.host_str()?;
        let on_storage = self
            .actions_storage_hosts
            .iter()
            .any(|suffix| host == suffix || host.ends_with(&format!(".{suffix}")));
        if !on_storage || url.scheme() != self.actions_storage_scheme {
            return None;
        }
        Some(self.http.get(url).send().await)
    }

    /// Record what each write made through `own_events`.
    pub(crate) fn with_own_events(mut self, own_events: Arc<OwnEvents>) -> Self {
        self.own_events = Some(own_events);
        self
    }

    /// The upstream URL for `path_and_query`, which starts with `/`.
    pub fn upstream_url(&self, upstream: GitHubUpstream, path_and_query: &str) -> String {
        let base = match upstream {
            GitHubUpstream::Api => &self.api_base,
            GitHubUpstream::Uploads => &self.uploads_base,
        };
        format!("{base}{path_and_query}")
    }

    /// Verify `task_token` and read the sandbox it was minted for.
    pub async fn authenticate(
        &self,
        task_token: Option<&str>,
    ) -> Result<SandboxScope, GitHubProxyError> {
        let scope = self
            .callers
            .authenticate(task_token)
            .await
            .map_err(|e| match e {
                CallerError::Unauthorized(_) | CallerError::SandboxGone => {
                    GitHubProxyError::Unauthorized(e.to_string())
                }
                CallerError::Upstream(message) => GitHubProxyError::Upstream(message),
            })?;
        if let Some(access) = &self.access {
            access
                .log(
                    "github",
                    &scope,
                    Operation::SourceControl(SourceControlProxy::GitHub),
                )
                .await;
        }
        Ok(scope)
    }

    /// The run-as identity's token for `requested`, else its token for the
    /// primary repository. Resolved per
    /// request, so an expired token is replaced rather than presented.
    ///
    /// `requested` is any repository the request names, not only one Moatless
    /// knows: the issuer's cap by the Task owner's role is the boundary.
    pub async fn token(
        &self,
        scope: &SandboxScope,
        requested: Option<&SourceControlRepo>,
    ) -> Result<String, GitHubProxyError> {
        let actor = self.actor(scope).await;
        // A capped identity's primary-repository token cannot see a sibling
        // repository. Falling back keeps a public repository the identity has
        // no role on, or an owner without the App, readable as before.
        if let Some(requested) = requested {
            match self
                .git_host_tokens
                .token(&actor, &requested.credential_account())
                .await
            {
                Ok(token) => return Ok(token),
                Err(error) => {
                    debug!(%error, repository = %requested, "No token for the requested repository, presenting the primary one");
                }
            }
        }

        let repository = self.primary_repository(scope).await?;
        match resolve_task_github_token(Some(&self.git_host_tokens), &actor, repository.as_ref())
            .await
        {
            Some(Ok(token)) => Ok(token),
            Some(Err(e)) => Err(credential_error(&e)),
            None => Err(GitHubProxyError::NoGitHubIdentity(
                "This task has no GitHub identity: its workspace's primary repository is not on \
                 GitHub or it places none"
                    .to_string(),
            )),
        }
    }

    /// The App's token for a write on `repository`, else the primary
    /// repository, per [`GitHostTokenIssuer::github_app_write`]; `None` means
    /// send it with [`Self::token`].
    ///
    /// arch-allow(provider-kind-branch): this proxy serves GitHub repositories only.
    pub async fn app_write(
        &self,
        scope: &SandboxScope,
        repository: Option<SourceControlRepo>,
    ) -> Result<Option<AppWriteToken>, GitHubProxyError> {
        let repository = match repository {
            Some(repository) => Some(repository),
            None => self
                .primary_repository(scope)
                .await?
                .and_then(|primary| primary.remote?.host_repo),
        };
        let Some(repository) =
            repository.filter(|r| r.provider() == SourceControlProviderKind::Github)
        else {
            return Ok(None);
        };
        let actor = self.actor(scope).await;
        self.git_host_tokens
            .github_app_write(&actor, repository.owner(), repository.name())
            .await
            .map_err(|error| {
                warn!(%error, repository = %repository, "No App token for a proxied GitHub write");
                match error {
                    GitHostTokenError::Forbidden { source, .. } => {
                        GitHubProxyError::NoGitHubIdentity(source.to_string())
                    }
                    error => credential_error(&error),
                }
            })
    }

    /// The GitHub login an authored write names in its text: whom `scope`'s
    /// [`Attribution`](moatless_types::attribution::Attribution) credits,
    /// unless GitHub already shows them as its author, which a write `by_app`
    /// never does.
    pub async fn credited_login(&self, scope: &SandboxScope, by_app: bool) -> Option<String> {
        let credited = self
            .git_host_tokens
            .credited_github_login(&scope.attribution)
            .await
            .unwrap_or_else(|error| {
                warn!(%error, sandbox_id = %scope.sandbox, "Failed to read who a GitHub write credits");
                None
            });
        let (person, login) = credited?;
        if by_app {
            return Some(login);
        }
        (self.actor(scope).await.user_id() != person).then_some(login)
    }

    /// Whom an opened pull request's description names above its text, per
    /// [`moatless_adapter_github_pr::pull_request_credits`].
    pub async fn pull_request_credits(&self, scope: &SandboxScope) -> PullRequestCredits {
        moatless_adapter_github_pr::pull_request_credits(
            self.git_host_tokens.as_ref(),
            &scope.attribution,
        )
        .await
    }

    /// The repository each of GraphQL `nodes` belongs to, in order, asked as
    /// `scope`'s own identity and then as the App, whose installation reads a
    /// sibling repository's node that the identity's capped token cannot;
    /// `None` for one GitHub does not say.
    pub async fn repositories_of_nodes(
        &self,
        scope: &SandboxScope,
        nodes: &[String],
    ) -> Vec<Option<SourceControlRepo>> {
        let mut found = vec![None; nodes.len()];
        if nodes.is_empty() || nodes.len() > NODE_LOOKUP_LIMIT {
            return found;
        }
        if let Ok(token) = self.token(scope, None).await {
            self.fill_node_repositories(&token, nodes, &mut found).await;
        }
        if found.iter().any(Option::is_none) {
            for token in self.git_host_tokens.github_app_lookup_tokens().await {
                self.fill_node_repositories(&token, nodes, &mut found).await;
                if found.iter().all(Option::is_some) {
                    break;
                }
            }
        }
        found
    }

    /// GitHub's answer to `document`, a `GraphqlOperations::schema_only` one
    /// alone, sent as the App, whose token no person's role caps; `None` with
    /// no App. The client's headers and query string are deliberately not
    /// sent: either could make GitHub read another document than this one.
    pub(crate) async fn read_schema(
        &self,
        document: reqwest::Body,
    ) -> Option<Result<reqwest::Response, reqwest::Error>> {
        let tokens = self.git_host_tokens.github_app_lookup_tokens().await;
        let request = self
            .http
            .post(self.upstream_url(GitHubUpstream::Api, "/graphql"))
            .bearer_auth(tokens.first()?)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(document);
        Some(request.send().await)
    }

    /// Fill in each `None` of `found` whose node `token` can read.
    async fn fill_node_repositories(
        &self,
        token: &str,
        nodes: &[String],
        found: &mut [Option<SourceControlRepo>],
    ) {
        const QUERY: &str = "query($ids: [ID!]!) { nodes(ids: $ids) { \
            ... on Repository { nameWithOwner } \
            ... on RepositoryNode { repository { nameWithOwner } } \
            ... on Release { repository { nameWithOwner } } \
            ... on DiscussionComment { discussion { repository { nameWithOwner } } } \
            ... on PullRequestReviewThread { pullRequest { repository { nameWithOwner } } } } }";
        let response = self
            .http
            .post(self.upstream_url(GitHubUpstream::Api, "/graphql"))
            .bearer_auth(token)
            .json(&serde_json::json!({ "query": QUERY, "variables": { "ids": nodes } }))
            .send()
            .await;
        let (status, answer) = match response {
            Ok(response) => (
                response.status(),
                response.json::<serde_json::Value>().await,
            ),
            Err(error) => {
                warn!(%error, "A GitHub node lookup got no answer");
                return;
            }
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                warn!(%status, %error, "A GitHub node lookup got no answer");
                return;
            }
        };
        if !answer
            .pointer("/data/nodes")
            .is_some_and(serde_json::Value::is_array)
        {
            let kinds: Vec<_> = answer["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|error| error["type"].as_str())
                .collect();
            warn!(%status, ?kinds, "A GitHub node lookup was refused");
            return;
        }
        for (index, slot) in found.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = answer
                    .pointer(&format!("/data/nodes/{index}"))
                    .and_then(node_repository);
            }
        }
    }

    /// The user a request from `scope` is made as, whose capabilities the
    /// policy adds.
    pub(crate) async fn run_as(&self, scope: &SandboxScope) -> String {
        self.actor(scope).await.user_id().to_string()
    }

    async fn actor(&self, scope: &SandboxScope) -> Actor {
        resolve_task_actor(
            Some(&self.workspaces),
            Some(&scope.workspace),
            scope.run_as.as_deref(),
            &scope.user,
        )
        .await
    }

    async fn primary_repository(
        &self,
        scope: &SandboxScope,
    ) -> Result<Option<Repository>, GitHubProxyError> {
        Ok(self
            .workspaces
            .placements(&WorkspaceId::new(scope.workspace.as_str()))
            .await
            .map_err(|e| {
                warn!(error = %e, workspace_id = %scope.workspace, "Failed to read the workspace placements");
                GitHubProxyError::Upstream("Failed to read the workspace".to_string())
            })?
            .into_iter()
            .next()
            .and_then(|placement| placement.repository))
    }
}

/// The repository in one `nodes` answer of `GitHubProxy::fill_node_repositories`.
fn node_repository(node: &serde_json::Value) -> Option<SourceControlRepo> {
    let slug = [
        "/nameWithOwner",
        "/repository/nameWithOwner",
        "/discussion/repository/nameWithOwner",
        "/pullRequest/repository/nameWithOwner",
    ]
    .iter()
    .find_map(|pointer| node.pointer(pointer)?.as_str())?;
    let (owner, name) = slug.split_once('/')?;
    Some(SourceControlRepo::github(owner, name))
}

fn credential_error(error: &GitHostTokenError) -> GitHubProxyError {
    warn!(%error, "No GitHub token for a proxied GitHub request");
    match error {
        GitHostTokenError::NoCredential { .. } | GitHostTokenError::Forbidden { .. } => {
            GitHubProxyError::NoGitHubIdentity(format!("This task has no GitHub identity: {error}"))
        }
        GitHostTokenError::Broken { .. } | GitHostTokenError::Store(_) => {
            GitHubProxyError::Upstream(error.to_string())
        }
    }
}

/// Whether `path_and_query` names an Actions download GitHub redirects to
/// signed storage: a job's or a run's log, or an artifact's `zip` archive.
fn reads_actions_download(path_and_query: &str) -> bool {
    let path = path_and_query.split('?').next().unwrap_or_default();
    let path = path.trim_end_matches('/');
    if !path.contains("/actions/") {
        return false;
    }
    let mut tail = path.rsplit('/');
    let (last, _id, kind) = (tail.next(), tail.next(), tail.next());
    last == Some("logs") || (last == Some("zip") && kind == Some("artifacts"))
}
