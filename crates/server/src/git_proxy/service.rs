//! Deciding which upstream a proxied git request reaches, and with whose
//! credential.

use moatless_types::workspace::WorkspaceId;
use std::sync::Arc;

use moatless_access::{Operation, Place, SourceControlProxy, TaskAccess};

use crate::source_control_policy::push::RefUpdate;
use moatless_adapter_github_pr::own_event::{self, Made};
use moatless_identity::forgejo::ForgejoInstances;
use moatless_loops::bindings::own_events::OwnEvents;
use moatless_ports::identity::{CommitIdentity, GitHostTokenError, GitHostTokenIssuer};
use moatless_sandbox_control::secrets::{resolve_task_actor, resolve_task_git_token};
use moatless_types::access_control::{Actor, Clearance, ScopeContext, ScopedResource};
use moatless_types::http::HttpStreamTimeouts;
use moatless_types::source_control::SourceControlAccount;
use moatless_workspace_ports::{RepoPlacement, RepositoryReader, WorkspaceResolver};
use moatless_workspace_types::repository::{
    GITLAB_HOST, Repository, RepositoryKind, SourceControlProviderKind, SourceControlRepo,
};
use tracing::warn;

use crate::git_proxy::push_claim::PushClaim;
use crate::git_proxy::push_watch::{PushWatch, PushWatchConfig};
use crate::git_proxy::sealed_fetch::{self, Wants};
use crate::proxy::caller::{CallerError, SandboxCallers, SandboxScope};
use crate::proxy::placement::places_host;
use crate::source_control_policy::WorkspacePolicy;
use crate::source_control_policy::push::BranchMove;
use moatless_source_control::SourceControlDrivers;

/// Where one proxied request goes, and what it presents on arrival.
pub struct Upstream {
    /// `https://{host}/{owner}/{name}.git`, rebuilt from the parsed remote.
    ///
    /// Honouring the stored `git_url`'s scheme would let one downgrade the
    /// connection its own credential travels over.
    pub base_url: String,
    /// What the proxy presents to `host`; see [`host_credential`].
    pub credential: Credential,
    /// The HTTP Basic username sent with the token. GitLab refuses an OAuth
    /// token under any username but `oauth2`; GitHub and Forgejo ignore it.
    pub username: &'static str,
    /// For the request log. The token is never logged.
    pub host: String,
    /// `{owner}/{name}` on `host`.
    pub path: String,
    /// The account on `host` whose run-as credential reaches the repository.
    pub account: SourceControlAccount,
    /// The identity the request runs as, whose `host` credential is presented
    /// unless the Workspace pins one.
    pub run_as: Actor,
    /// The Workspace of the Sandbox the task token names.
    pub workspace_id: String,
    /// The Sandbox the task token names, for the policy's log line.
    pub sandbox_id: String,
    /// The Task a push is claimed for; see [`SandboxScope::task`].
    pub task_id: Option<String>,
}

/// What a proxied request presents to its host.
#[derive(Debug, PartialEq, Eq)]
pub enum Credential {
    /// Sent as the HTTP Basic password, which is how git hosts take a token
    /// over smart-HTTP.
    Token(String),
    /// [`Self::Token`], but the App's or instance bot's per
    /// [`bot_push_token`]: not capped to what the run-as identity may do.
    Bot(String),
    /// Nothing is sent. `because` is why the run-as identity has no token for
    /// the repository, quoted back to git when the host then answers 404.
    Anonymous { because: String },
}

impl Credential {
    /// The token to send, or `None` to fetch anonymously.
    pub fn token(&self) -> Option<&str> {
        match self {
            Self::Token(token) | Self::Bot(token) => Some(token),
            Self::Anonymous { .. } => None,
        }
    }
}

impl Upstream {
    /// arch-allow(provider-kind-branch): the basic-auth user each provider's git server expects.
    fn new(
        repo: &SourceControlRepo,
        credential: Credential,
        actor: &Actor,
        caller: SandboxScope,
    ) -> Self {
        let host = repo.host().to_string();
        Self {
            base_url: format!("https://{host}/{}/{}.git", repo.owner(), repo.name()),
            host,
            credential,
            username: match repo.provider() {
                SourceControlProviderKind::Gitlab => "oauth2",
                SourceControlProviderKind::Github | SourceControlProviderKind::Forgejo => {
                    "x-access-token"
                }
            },
            path: format!("{}/{}", repo.owner(), repo.name()),
            account: repo.credential_account(),
            run_as: actor.clone(),
            workspace_id: caller.workspace,
            sandbox_id: caller.sandbox,
            task_id: caller.task,
        }
    }
}

/// What git shows, as `remote:` lines, when `upstream`'s host answers 404.
///
/// Safe to name the repository: the proxy only reaches the host for one the
/// caller may already use here, so this confirms no guessed id. `login` is the
/// Moatless login of [`Upstream::run_as`], not the host account.
fn refusal_message(upstream: &Upstream, login: Option<&str>) -> String {
    let user = match login {
        Some(login) => format!("{login} ({})", upstream.run_as.user_id()),
        None => upstream.run_as.user_id().to_string(),
    };
    if let Credential::Anonymous { because } = &upstream.credential {
        return format!(
            "{host} answered not found for {path}.\n\
             Moatless user {user}, this task's run-as identity, has no {host} token for it \
             ({because}), so the proxy fetched anonymously.\n\
             Either {path} does not exist on {host}, or it is private: give that user a \
             {host} credential that reaches it.\n",
            host = upstream.host,
            path = upstream.path,
        );
    }
    format!(
        "{host} answered not found for {path}.\n\
         The proxy presented the {host} credential of Moatless user {user}, this task's \
         run-as identity, or the one workspace {workspace} pins for {host}, which outranks it.\n\
         Either {path} does not exist on {host}, or the account behind that credential \
         cannot read it: grant that account read access on {host}.\n",
        host = upstream.host,
        path = upstream.path,
        workspace = upstream.workspace_id,
    )
}

#[derive(Debug, thiserror::Error)]
pub enum GitProxyError {
    /// Every rejection of the caller's own credential. The message is returned
    /// to git, which shows it to the person watching the clone.
    #[error("{0}")]
    Unauthorized(String),
    /// No repository this token may reach answers to that id. Deliberately not
    /// distinguished from "no such repository": the id is guessable, and a
    /// distinct 403 would confirm one that exists.
    #[error("Repository not found")]
    NotFound,
    /// The repository resolved but its credential did not.
    #[error("{0}")]
    Upstream(String),
}

/// Resolves a proxied git request to an upstream and a credential.
pub struct GitProxy {
    callers: Arc<SandboxCallers>,
    workspaces: Arc<dyn WorkspaceResolver>,
    repositories: Arc<dyn RepositoryReader>,
    users: Arc<dyn CommitIdentity>,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    /// The Forgejo hosts an admin registered, which `/git/forgejo/{host}` may
    /// reach beside the placed ones; `None` admits only placed hosts.
    forgejo_instances: Option<Arc<ForgejoInstances>>,
    /// Whose token a push goes out with, per [`bot_push_token`]; `None`
    /// pushes as the run-as identity.
    drivers: Option<Arc<SourceControlDrivers>>,
    /// Decides which refs a push may update.
    pub(crate) policy: Arc<WorkspacePolicy>,
    /// Where a pushed commit is claimed for its Task; `None` claims nothing.
    own_events: Option<Arc<OwnEvents>>,
    /// Where a GitHub push is checked after it lands; `None` checks nothing.
    push_watch: Option<PushWatchConfig>,
    /// Where each request's Task access decision is logged; `None` logs none.
    access: Option<Arc<crate::sandbox_access::SandboxAccesses>>,
    /// The [`Wants::key`] of each Sealed fetch logged in the last minutes, so
    /// a fetch's later negotiation rounds log nothing.
    logged_fetches: moka::future::Cache<String, ()>,
    pub(crate) http: reqwest::Client,
}

/// Idle, not total: a pack streams for as long as the repository is big.
///
/// Redirects are returned rather than followed, so a host answers only for
/// itself: a followed one reaches an origin of the host's choosing.
///
/// Panics when the TLS backend cannot be loaded, as `reqwest::Client::new`
/// does.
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

impl GitProxy {
    pub(crate) fn new(
        callers: Arc<SandboxCallers>,
        workspaces: Arc<dyn WorkspaceResolver>,
        repositories: Arc<dyn RepositoryReader>,
        users: Arc<dyn CommitIdentity>,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
        policy: Arc<WorkspacePolicy>,
        timeouts: HttpStreamTimeouts,
    ) -> Self {
        Self {
            callers,
            workspaces,
            repositories,
            users,
            git_host_tokens,
            forgejo_instances: None,
            drivers: None,
            policy,
            own_events: None,
            push_watch: None,
            access: None,
            logged_fetches: moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(std::time::Duration::from_secs(300))
                .build(),
            // `FORWARDED_REQUEST_HEADERS` copies git's own `User-Agent` over
            // this default, so it covers only a client that sends none. See
            // `moatless_core::USER_AGENT`.
            http: http_client(timeouts),
        }
    }

    /// Admit the Forgejo hosts `instances` registers to [`Self::resolve_forgejo`].
    pub(crate) fn with_forgejo_instances(mut self, instances: Arc<ForgejoInstances>) -> Self {
        self.forgejo_instances = Some(instances);
        self
    }

    /// Push as the App or instance bot `drivers` hand out; see
    /// [`bot_push_token`].
    pub(crate) fn with_drivers(mut self, drivers: Arc<SourceControlDrivers>) -> Self {
        self.drivers = Some(drivers);
        self
    }

    /// Log each request's Task access decision through `access`.
    pub(crate) fn with_access(
        mut self,
        access: Option<Arc<crate::sandbox_access::SandboxAccesses>>,
    ) -> Self {
        self.access = access;
        self
    }

    /// Record pushes through `own_events`; see [`PushClaim`].
    pub(crate) fn with_own_events(mut self, own_events: Arc<OwnEvents>) -> Self {
        self.own_events = Some(own_events);
        self
    }

    /// Check each GitHub push through `api_base` once it lands; see
    /// [`crate::git_proxy::push_watch`].
    pub(crate) fn with_push_watch(mut self, api_base: &str) -> Self {
        self.push_watch = Some(PushWatchConfig {
            api_base: api_base.to_string(),
            timing: crate::git_proxy::push_watch::Timing::default(),
        });
        self
    }

    /// The watch for a push to `upstream` moving `moves`, or `None` when the
    /// push is not to github.com, moves no existing branch, or presents no
    /// token to check it with.
    pub(super) fn push_watch(
        &self,
        upstream: &Upstream,
        moves: Vec<BranchMove>,
    ) -> Option<PushWatch> {
        let config = self.push_watch.clone()?;
        let (owner, repo) = upstream.path.split_once('/')?;
        let token = upstream.credential.token()?;
        if upstream.host != "github.com" || moves.is_empty() {
            return None;
        }
        Some(PushWatch {
            http: self.http.clone(),
            config,
            git_url: upstream.base_url.clone(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            username: upstream.username,
            token: token.to_string(),
            moves,
            claim: self.push_claim(upstream),
        })
    }

    /// Where the commits of a push to `upstream` are claimed; `None` for a
    /// push with no Task, or to a host other than github.com.
    pub(super) fn push_claim(&self, upstream: &Upstream) -> Option<PushClaim> {
        let (owner, repo) = upstream.path.split_once('/')?;
        if upstream.host != "github.com" {
            return None;
        }
        Some(PushClaim {
            own_events: self.own_events.clone()?,
            task_id: upstream.task_id.clone()?,
            owner: owner.to_string(),
            repo: repo.to_string(),
        })
    }

    /// `upstream` with a [`Credential::Bot`] replaced by the run-as identity's
    /// own token, for a push only `log` mode lets through.
    pub(super) async fn as_run_as(&self, upstream: Upstream) -> Result<Upstream, GitProxyError> {
        if !matches!(upstream.credential, Credential::Bot(_)) {
            return Ok(upstream);
        }
        let resolved = self
            .git_host_tokens
            .token(&upstream.run_as, &upstream.account)
            .await;
        let credential = host_credential(resolved, true, &upstream.host)?;
        Ok(Upstream {
            credential,
            ..upstream
        })
    }

    /// Resolve `repository_id` for the sandbox `task_token` was minted for;
    /// `push` is a `receive-pack`, sent per [`bot_push_token`].
    ///
    /// The credential is the *run-as* identity's, not the token's `userId`.
    /// Authorization checks the Workspace's placements first, then every
    /// repository the token's own identity may use.
    pub async fn resolve(
        &self,
        repository_id: &str,
        task_token: &str,
        push: bool,
    ) -> Result<Upstream, GitProxyError> {
        let caller = self.authenticate(task_token).await?;
        let placements = self.placements(&caller).await?;
        let placed = placements
            .iter()
            .find(|placement| placement.repository_id == repository_id)
            .and_then(|placement| placement.repository.clone());

        let repository = match placed {
            Some(repository) => repository,
            None => usable_repository(
                &self.repositories,
                &self.users,
                &caller.token_user,
                repository_id,
            )
            .await
            .ok_or(GitProxyError::NotFound)?,
        };

        let repo = git_host_repo(&repository)
            .ok_or(GitProxyError::NotFound)?
            .clone();
        if !gitlab_host_admitted(&repo, &placements) {
            warn!(host = %repo.host(), workspace_id = %caller.workspace, "Refused a git request to a GitLab host the workspace does not place");
            return Err(GitProxyError::NotFound);
        }
        let actor = self.actor(&caller).await;

        // Through the resolver the pre-provision preflight uses, so a clone this
        // proxy refuses is one `preflight_validate_git_credential` would have
        // refused before any pod existed.
        if let Some(token) = bot_push_token(self.drivers.as_deref(), &actor, &repo, push).await? {
            return Ok(Upstream::new(&repo, Credential::Bot(token), &actor, caller));
        }
        let resolved =
            resolve_task_git_token(Some(&self.git_host_tokens), &actor, Some(&repository)).await;
        let credential = registered_credential(resolved, repository.kind, push, repo.host())?;
        Ok(Upstream::new(&repo, credential, &actor, caller))
    }

    /// Resolve `{owner}/{name}` on github.com, registered or not, for the
    /// sandbox `task_token` was minted for; `push` is a `receive-pack`, sent
    /// per [`bot_push_token`].
    ///
    /// No placement or repository row is consulted: the run-as identity's own
    /// GitHub credential is the whole authorization ([`host_credential`]).
    pub async fn resolve_github(
        &self,
        owner: &str,
        name: &str,
        task_token: &str,
        push: bool,
    ) -> Result<Upstream, GitProxyError> {
        let repo = github_repo(owner, name).ok_or(GitProxyError::NotFound)?;
        let caller = self.authenticate(task_token).await?;
        self.log_registered(&caller, &repo).await;
        let actor = self.actor(&caller).await;
        if let Some(token) = bot_push_token(self.drivers.as_deref(), &actor, &repo, push).await? {
            return Ok(Upstream::new(&repo, Credential::Bot(token), &actor, caller));
        }
        let resolved = self
            .git_host_tokens
            .token(&actor, &repo.credential_account())
            .await;
        let credential = host_credential(resolved, push, repo.host())?;
        Ok(Upstream::new(&repo, credential, &actor, caller))
    }

    /// Resolve `path` (`{group…}/{name}`) on the GitLab instance `host`,
    /// registered or not; `push` is a `receive-pack`.
    ///
    /// `host` must pass [`gitlab_host_admitted`].
    pub async fn resolve_gitlab(
        &self,
        host: &str,
        path: &str,
        task_token: &str,
        push: bool,
    ) -> Result<Upstream, GitProxyError> {
        let repo = gitlab_repo(host, path).ok_or(GitProxyError::NotFound)?;
        let caller = self.authenticate(task_token).await?;
        self.log_registered(&caller, &repo).await;
        if !gitlab_host_admitted(&repo, &self.placements(&caller).await?) {
            warn!(host, workspace_id = %caller.workspace, "Refused a git request to a GitLab host the workspace does not place");
            return Err(GitProxyError::NotFound);
        }
        let actor = self.actor(&caller).await;
        let resolved = self
            .git_host_tokens
            .token(&actor, &SourceControlAccount::Gitlab)
            .await;
        let credential = host_credential(resolved, push, repo.host())?;
        Ok(Upstream::new(&repo, credential, &actor, caller))
    }

    /// Resolve `{owner}/{name}` on the Forgejo instance `host`, registered as a
    /// repository or not; `push` is a `receive-pack`.
    ///
    /// `host` must be an instance an admin registered or the host of a Forgejo
    /// repository the Workspace places: the proxy fetches from it, so a
    /// pod-chosen host would let a pod reach any HTTPS origin from the backend.
    pub async fn resolve_forgejo(
        &self,
        host: &str,
        owner: &str,
        name: &str,
        task_token: &str,
        push: bool,
    ) -> Result<Upstream, GitProxyError> {
        let repo = forgejo_repo(host, owner, name).ok_or(GitProxyError::NotFound)?;
        let caller = self.authenticate(task_token).await?;
        self.log_registered(&caller, &repo).await;
        let allowed = host_placed(&self.workspaces, &caller.workspace, &repo).await?
            || self.forgejo_declared(repo.host());
        if !allowed {
            warn!(host, workspace_id = %caller.workspace, "Refused a git request to a Forgejo host that is neither declared nor placed");
            return Err(GitProxyError::NotFound);
        }
        let actor = self.actor(&caller).await;
        if let Some(token) = bot_push_token(self.drivers.as_deref(), &actor, &repo, push).await? {
            return Ok(Upstream::new(&repo, Credential::Bot(token), &actor, caller));
        }
        let resolved = self
            .git_host_tokens
            .token(&actor, &repo.credential_account())
            .await;
        let credential = host_credential(resolved, push, repo.host())?;
        Ok(Upstream::new(&repo, credential, &actor, caller))
    }

    /// The repositories `caller`'s Workspace places.
    async fn placements(&self, caller: &SandboxScope) -> Result<Vec<RepoPlacement>, GitProxyError> {
        self.workspaces
            .placements(&WorkspaceId::new(caller.workspace.as_str()))
            .await
            .map_err(|e| {
                warn!(error = %e, workspace_id = %caller.workspace, "Failed to read the workspace placements");
                GitProxyError::Upstream("Failed to read the workspace".to_string())
            })
    }

    /// Whether `connections` declares `host` as a Forgejo instance.
    fn forgejo_declared(&self, host: &str) -> bool {
        self.forgejo_instances
            .as_ref()
            .is_some_and(|instances| instances.declared(host))
    }

    /// The Sandbox and Workspace a task token names.
    async fn authenticate(&self, task_token: &str) -> Result<SandboxScope, GitProxyError> {
        let scope = self
            .callers
            .authenticate(Some(task_token))
            .await
            .map_err(|e| match e {
                CallerError::Unauthorized(message) => GitProxyError::Unauthorized(message),
                CallerError::SandboxGone => GitProxyError::NotFound,
                CallerError::Upstream(message) => GitProxyError::Upstream(message),
            })?;
        if let Some(access) = &self.access {
            access
                .log(
                    "git",
                    &scope,
                    Operation::SourceControl(SourceControlProxy::Git),
                )
                .await;
        }
        Ok(scope)
    }

    /// The access of the Sandbox `sandbox_id` when it is Sealed.
    pub(crate) async fn sealed(&self, sandbox_id: &str) -> Option<TaskAccess> {
        self.access.as_ref()?.sealed(sandbox_id).await
    }

    /// Logs, for a Sealed caller, whether `repo`, which a URL route names, is
    /// a registered repository. A Trusted caller costs no lookup.
    async fn log_registered(&self, caller: &SandboxScope, repo: &SourceControlRepo) {
        let Some(access) = self.sealed(&caller.sandbox).await else {
            return;
        };
        let registered = self.registered(&caller.workspace, repo).await;
        crate::sandbox_access::log_at(
            "git",
            &caller.sandbox,
            &access,
            Operation::SourceControl(SourceControlProxy::Git),
            Place::Repository { registered },
            &format!("{}/{}/{}", repo.host(), repo.owner(), repo.name()),
        );
    }

    /// Whether `repo` is placed in `workspace_id` or is a global repository;
    /// a failed read answers no.
    async fn registered(&self, workspace_id: &str, repo: &SourceControlRepo) -> bool {
        let same = |other: &SourceControlRepo| {
            other.host().eq_ignore_ascii_case(repo.host())
                && other.owner().eq_ignore_ascii_case(repo.owner())
                && other.name().eq_ignore_ascii_case(repo.name())
        };
        let placed = self
            .workspaces
            .placements(&WorkspaceId::new(workspace_id))
            .await
            .is_ok_and(|placements| {
                placements
                    .iter()
                    .filter_map(|p| p.repository.as_ref())
                    .filter_map(git_host_repo)
                    .any(same)
            });
        let url = format!("https://{}/{}/{}", repo.host(), repo.owner(), repo.name());
        placed
            || matches!(
                self.repositories.global_by_remote_url(&url).await,
                Ok(Some(_))
            )
    }

    /// Whether `key` ([`Wants::key`]) is a fetch not logged in the last
    /// minutes, marking it logged.
    pub(crate) async fn first_round(&self, key: &str) -> bool {
        self.logged_fetches
            .entry(key.to_string())
            .or_insert(())
            .await
            .is_fresh()
    }

    /// Logs, for the Sealed `access`, the branches a fetch from `upstream`
    /// wants: one line, naming the first refused branch and how many more.
    /// Reads the host's advertisement for their names.
    pub(crate) async fn log_sealed_fetch(
        &self,
        upstream: &Upstream,
        access: &TaskAccess,
        wants: &Wants,
    ) {
        let url = format!("{}/info/refs?service=git-upload-pack", upstream.base_url);
        let mut request = self.http.get(url);
        if let Some(token) = upstream.credential.token() {
            request = request.basic_auth(upstream.username, Some(token));
        }
        let body = match request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
        {
            Ok(response) => response.bytes().await.ok(),
            Err(error) => {
                warn!(%error, host = %upstream.host, "Could not read the advertisement a Sealed fetch is checked against");
                None
            }
        };
        let Some(advert) = body.as_deref().and_then(sealed_fetch::advertisement) else {
            return;
        };
        let pushed = self.pushed(upstream).await;
        let (owner, repo) = upstream
            .path
            .split_once('/')
            .unwrap_or((&upstream.path, ""));
        let own = |oid: &str| {
            let event = own_event::event(
                moatless_types::source_control::SourceControlProviderKind::Github,
                owner,
                repo,
                &Made::Push(oid.to_string()),
            );
            pushed.contains(&event.external_id)
        };
        let fetched = sealed_fetch::classify(&advert, wants, own);
        let refused: Vec<_> = fetched.iter().filter(|f| !f.default && !f.own).collect();
        let Some(shown) = refused.first().copied().or(fetched.first()) else {
            return;
        };
        let more = match refused.len() {
            0 | 1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        crate::sandbox_access::log_at(
            "git",
            &upstream.sandbox_id,
            access,
            Operation::SourceControl(SourceControlProxy::Git),
            Place::Branch {
                default: shown.default,
                own: shown.own,
            },
            &format!("{}/{} {}{more}", upstream.host, upstream.path, shown.name),
        );
    }

    /// Every event id `upstream`'s Task made: GitHub pushes are claimed
    /// ([`Self::push_claim`]), so another host's are never own.
    async fn pushed(&self, upstream: &Upstream) -> std::collections::HashSet<String> {
        let (Some(own_events), Some(task_id)) = (&self.own_events, &upstream.task_id) else {
            return Default::default();
        };
        if upstream.host != "github.com" {
            return Default::default();
        }
        own_events
            .made(task_id)
            .await
            .inspect_err(
                |error| warn!(%error, task_id, "Could not read the commits a Sealed task pushed"),
            )
            .map_or_default(|made| made.into_iter().collect())
    }

    /// Writes a decision-log line for each capability a push to `upstream`
    /// uses. Refuses nothing, like [`crate::sandbox_access::SandboxAccesses::log`].
    pub(crate) async fn log_push(&self, upstream: &Upstream, updates: &[RefUpdate]) {
        let Some(access) = &self.access else {
            return;
        };
        let (owner, name) = upstream
            .path
            .split_once('/')
            .unwrap_or((&upstream.path, ""));
        let repository = crate::source_control_policy::repo_key(&upstream.host, owner, name);
        let used = self
            .policy
            .push_capabilities(
                &upstream.workspace_id,
                upstream.run_as.user_id(),
                &repository,
                updates,
            )
            .await;
        for capability in used {
            access
                .log_sandbox(
                    "git",
                    &upstream.sandbox_id,
                    &upstream.sandbox_id,
                    Operation::SourceControlWrite(capability),
                )
                .await;
        }
    }

    /// The identity whose credential a request from `caller` presents, on
    /// behalf of the Sandbox's driver.
    async fn actor(&self, caller: &SandboxScope) -> Actor {
        resolve_task_actor(
            Some(&self.workspaces),
            Some(&caller.workspace),
            caller.run_as.as_deref(),
            &caller.user,
        )
        .await
    }

    /// The body answering a 404 from `upstream`'s host; see [`refusal_message`].
    ///
    /// Reads the login here rather than in [`Self::resolve`], which every
    /// proxied request pays for.
    pub async fn refusal(&self, upstream: &Upstream) -> String {
        let login = match self.users.git_identity(upstream.run_as.user_id()).await {
            Ok(identity) => identity.map(|identity| identity.login),
            Err(e) => {
                warn!(error = %e, user_id = %upstream.run_as.user_id(), "Failed to read the run-as login for a git refusal");
                None
            }
        };
        refusal_message(upstream, login.as_deref())
    }
}

/// The repository `user_id` may fetch and push by id, or `None` if not.
///
/// `user_id` is the pod's own identity (`created_by`), not the run-as actor,
/// checked via `ScopeContext::can_use_repository` against the row's owner.
/// Returns `None` for a hidden, unauthorized, or unreadable repository.
async fn usable_repository(
    repositories: &Arc<dyn RepositoryReader>,
    users: &Arc<dyn CommitIdentity>,
    user_id: &str,
    repository_id: &str,
) -> Option<Repository> {
    let ctx = ScopeContext::new(
        user_id.to_string(),
        matches!(users.is_platform_admin(user_id).await, Ok(true)),
        Clearance::Unnarrowed,
    );
    let repository = repositories
        .describe(&ctx, repository_id)
        .await
        .map_err(|e| {
            warn!(error = %e, repository_id, "Failed to read a repository for a proxied git request");
        })
        .ok()??;
    let owner = ScopedResource::borrowed(
        repository.scope,
        repository
            .owner_user_id
            .as_deref()
            .or(repository.created_by.as_deref()),
    );
    ctx.can_use_repository(&owner).then_some(repository)
}

/// The remote a proxied request forwards to, or `None` when the repository
/// names none this proxy can address.
///
/// A row naming no provider, or a remote URL its provider's parser rejects, has
/// no host to forward to.
fn git_host_repo(repository: &Repository) -> Option<&SourceControlRepo> {
    repository.remote.as_ref()?.host_repo.as_ref()
}

/// `owner/name` on github.com as a git URL path names it, or `None` for one
/// GitHub could not hold.
///
/// Checked here rather than left to GitHub: both halves are interpolated into
/// the upstream URL, so a `..` or a `/` would address some other path on it.
fn github_repo(owner: &str, name: &str) -> Option<SourceControlRepo> {
    let name = name.strip_suffix(".git").unwrap_or(name);
    let owner_ok = !owner.is_empty()
        && owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    let name_ok = !matches!(name, "" | "." | "..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    (owner_ok && name_ok).then(|| SourceControlRepo::github(owner, name))
}

/// `{group…}/{name}` on GitLab `host` as a git URL path names it, or `None`
/// for a host or path GitLab could not hold.
///
/// Checked as [`github_repo`] is: each piece is interpolated into the
/// upstream URL.
fn gitlab_repo(host: &str, path: &str) -> Option<SourceControlRepo> {
    let host = proxied_host(host)?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.rsplit_once('/')?;
    (path_segment_ok(name) && owner.split('/').all(path_segment_ok))
        .then(|| SourceControlRepo::new(SourceControlProviderKind::Gitlab, host, owner, name))
}

/// `{owner}/{name}` on Forgejo `host` as a git URL path names it, or `None`
/// for a host or path Forgejo could not hold.
fn forgejo_repo(host: &str, owner: &str, name: &str) -> Option<SourceControlRepo> {
    let host = proxied_host(host)?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    (path_segment_ok(owner) && path_segment_ok(name))
        .then(|| SourceControlRepo::new(SourceControlProviderKind::Forgejo, host, owner, name))
}

/// `host` lowercased, or `None` unless it is a dotted DNS name. It carries no
/// port or userinfo, so it names one HTTPS origin.
fn proxied_host(host: &str) -> Option<String> {
    let host = host.to_ascii_lowercase();
    let ok = host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    ok.then_some(host)
}

/// One `/`-free piece of a repository path that cannot leave it.
fn path_segment_ok(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Whether `repo`, when on GitLab, is on `gitlab.com` or the host of a GitLab
/// repository in `placements`, its Workspace's; true for any other provider.
///
/// arch-allow(provider-kind-branch): only a GitLab token names no host, so one a sandbox chose would get it.
fn gitlab_host_admitted(repo: &SourceControlRepo, placements: &[RepoPlacement]) -> bool {
    repo.provider() != SourceControlProviderKind::Gitlab
        || repo.host().eq_ignore_ascii_case(GITLAB_HOST)
        || places_host(placements, repo.provider(), repo.host())
}

/// [`crate::proxy::placement::host_placed`] for `repo`'s provider and host.
async fn host_placed(
    workspaces: &Arc<dyn WorkspaceResolver>,
    workspace_id: &str,
    repo: &SourceControlRepo,
) -> Result<bool, GitProxyError> {
    crate::proxy::placement::host_placed(workspaces, workspace_id, repo.provider(), repo.host())
        .await
        .map_err(|e| {
            warn!(error = %e, workspace_id, "Failed to read the workspace placements");
            GitProxyError::Upstream("Failed to read the workspace".to_string())
        })
}

/// The App's or instance bot's token when `push` goes to `repo`, per its
/// driver's `credentials` facet; `None` sends the run-as token.
async fn bot_push_token(
    drivers: Option<&SourceControlDrivers>,
    actor: &Actor,
    repo: &SourceControlRepo,
    push: bool,
) -> Result<Option<String>, GitProxyError> {
    let Some(drivers) = drivers.filter(|_| push) else {
        return Ok(None);
    };
    let driver = match drivers.for_repo(repo).await {
        Ok(driver) => driver,
        Err(error) => {
            warn!(%error, %repo, "No driver for a push; pushing as the run-as identity");
            return Ok(None);
        }
    };
    let bot = driver
        .credentials
        .write_token(actor, repo)
        .await
        .map_err(|error| credential_error(&error, repo.host()))?;
    Ok(bot.map(|bot| bot.token))
}

/// The identity's token, or anonymous for a fetch it has no token to reach:
/// `NoCredential`, or `Forbidden` as for an App not installed on the owner.
///
/// Deliberately anonymous rather than refused: public installs and submodules
/// come here, and anonymous reaches only public repos. A push, or a `Broken`
/// credential, is refused rather than hidden.
fn host_credential(
    resolved: Result<String, GitHostTokenError>,
    push: bool,
    host: &str,
) -> Result<Credential, GitProxyError> {
    match resolved {
        Ok(token) => Ok(Credential::Token(token)),
        Err(e @ (GitHostTokenError::NoCredential { .. } | GitHostTokenError::Forbidden { .. }))
            if !push =>
        {
            Ok(Credential::Anonymous {
                because: e.to_string(),
            })
        }
        Err(e) => Err(credential_error(&e, host)),
    }
}

/// The credential for a registered repository: the identity's token, else
/// [`host_credential`]'s anonymous fetch for a `Template` only. Preflight starts
/// a `Template` with no credential (`requires_credential_preflight`), so
/// refusing its clone here fails a sandbox that already started.
fn registered_credential(
    resolved: Option<Result<String, GitHostTokenError>>,
    kind: RepositoryKind,
    push: bool,
    host: &str,
) -> Result<Credential, GitProxyError> {
    match resolved {
        Some(Ok(token)) => Ok(Credential::Token(token)),
        Some(Err(e)) if kind == RepositoryKind::Template => host_credential(Err(e), push, host),
        Some(Err(e)) => Err(credential_error(&e, host)),
        // Unreachable: the caller's `git_host_repo` answered for this same
        // repository, and this is the condition it maps to `NotFound`.
        None => Err(GitProxyError::NotFound),
    }
}

fn credential_error(error: &GitHostTokenError, host: &str) -> GitProxyError {
    warn!(%error, host, "No credential for a proxied git request");
    match error {
        GitHostTokenError::NoCredential { .. } | GitHostTokenError::Forbidden { .. } => {
            GitProxyError::Unauthorized(error.to_string())
        }
        GitHostTokenError::Broken { .. } | GitHostTokenError::Store(_) => {
            GitProxyError::Upstream(error.to_string())
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use moatless_core::sandbox_jwt::{StaticTokenGenerations, generate_user_auth_token};
    use moatless_ports::identity::{AppWriteToken, MockCommitIdentity, MockGitHostTokenIssuer};
    use moatless_types::access_control::Scope;
    use moatless_types::store::StoreError;
    use moatless_workspace_ports::{MockRepositoryReader, MockWorkspaceResolver};
    use moatless_workspace_types::repository::SourceControlProviderKind;

    const POD_USER: &str = "user-1";
    const SECRET: &str = "git-proxy-test-secret";

    fn repository(scope: Scope, owner_user_id: Option<&str>) -> Repository {
        Repository {
            id: "repo-1".to_string(),
            name: "config-default".to_string(),
            kind: RepositoryKind::Git,
            remote: Some(moatless_workspace_types::repository::RepositoryRemote {
                url: "https://git.example.com/owner/config-default.git".to_string(),
                host_repo: Some(
                    moatless_workspace_types::repository::SourceControlRepo::new(
                        SourceControlProviderKind::Forgejo,
                        "git.example.com",
                        "owner",
                        "config-default",
                    ),
                ),
            }),
            default_branch: None,
            description: None,
            provider: Some(SourceControlProviderKind::Forgejo),
            scope,
            owner_user_id: owner_user_id.map(str::to_string),
            created_by: None,
            deleted: false,
            created_at: None,
            updated_at: None,
        }
    }

    /// A reader answering `shown` for every id, and an identity that is
    /// nobody's admin.
    fn ports(
        shown: Result<Option<Repository>, String>,
    ) -> (Arc<dyn RepositoryReader>, Arc<dyn CommitIdentity>) {
        let mut repositories = MockRepositoryReader::new();
        repositories
            .expect_describe()
            .returning(move |_, _| shown.clone().map_err(StoreError::new));
        let mut users = MockCommitIdentity::new();
        users.expect_is_platform_admin().returning(|_| Ok(false));
        (Arc::new(repositories), Arc::new(users))
    }

    #[tokio::test]
    async fn a_global_repository_outside_the_workspace_is_usable() {
        let (repositories, users) = ports(Ok(Some(repository(Scope::Global, None))));

        let found = usable_repository(&repositories, &users, POD_USER, "repo-1").await;

        assert_eq!(found.map(|repo| repo.id), Some("repo-1".to_string()));
    }

    #[tokio::test]
    async fn a_repository_the_reader_hides_is_not_usable() {
        let (repositories, users) = ports(Ok(None));

        assert!(
            usable_repository(&repositories, &users, POD_USER, "repo-1")
                .await
                .is_none()
        );
    }

    /// The scoped read already filters this one. The gate runs anyway, so a
    /// reader that widens later does not widen the proxy with it.
    #[tokio::test]
    async fn a_repository_owned_by_somebody_else_is_not_usable() {
        let (repositories, users) = ports(Ok(Some(repository(Scope::User, Some("user-2")))));

        assert!(
            usable_repository(&repositories, &users, POD_USER, "repo-1")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_failed_read_is_not_usable() {
        let (repositories, users) = ports(Err("database is down".to_string()));

        assert!(
            usable_repository(&repositories, &users, POD_USER, "repo-1")
                .await
                .is_none()
        );
    }

    fn upstream() -> Upstream {
        Upstream {
            base_url: "https://github.com/soaplabs/moatless.git".to_string(),
            credential: Credential::Token("secret-token".to_string()),
            username: "x-access-token",
            host: "github.com".to_string(),
            path: "soaplabs/moatless".to_string(),
            account: SourceControlRepo::github("soaplabs", "moatless").credential_account(),
            run_as: Actor::of(POD_USER),
            workspace_id: "ws_1".to_string(),
            sandbox_id: "sandbox-1".to_string(),
            task_id: None,
        }
    }

    #[test]
    fn a_refusal_names_the_repository_the_host_and_the_moatless_run_as_user() {
        let refusal = refusal_message(&upstream(), Some("SoapBot"));

        assert!(refusal.starts_with("github.com answered not found for soaplabs/moatless.\n"));
        assert!(refusal.contains("Moatless user SoapBot (user-1)"));
        assert!(refusal.contains("workspace ws_1"));
        assert!(refusal.contains("does not exist on github.com"));
        assert!(!refusal.contains("secret-token"));
    }

    #[test]
    fn an_identity_with_no_github_connection_fetches_anonymously_but_never_pushes() {
        let missing = || {
            Err(GitHostTokenError::NoCredential {
                actor: Actor::of(POD_USER),
                provider: SourceControlProviderKind::Github,
                host: None,
            })
        };
        assert!(matches!(
            host_credential(missing(), false, "github.com").unwrap(),
            Credential::Anonymous { .. }
        ));
        assert!(matches!(
            host_credential(missing(), true, "github.com"),
            Err(GitProxyError::Unauthorized(_))
        ));
        assert_eq!(
            host_credential(Ok("ghs".to_string()), true, "github.com").unwrap(),
            Credential::Token("ghs".to_string())
        );
        let broken = Err(GitHostTokenError::Store(StoreError::new("down")));
        assert!(matches!(
            host_credential(broken, false, "github.com"),
            Err(GitProxyError::Upstream(_))
        ));
    }

    #[test]
    fn only_a_template_with_no_credential_is_fetched_anonymously() {
        let missing = || {
            Some(Err(GitHostTokenError::NoCredential {
                actor: Actor::of(POD_USER),
                provider: SourceControlProviderKind::Github,
                host: None,
            }))
        };
        assert!(matches!(
            registered_credential(missing(), RepositoryKind::Template, false, "github.com"),
            Ok(Credential::Anonymous { .. })
        ));
        assert!(matches!(
            registered_credential(missing(), RepositoryKind::Template, true, "github.com"),
            Err(GitProxyError::Unauthorized(_))
        ));
        assert!(matches!(
            registered_credential(missing(), RepositoryKind::Git, false, "github.com"),
            Err(GitProxyError::Unauthorized(_))
        ));
    }

    /// The bot whose App is not installed on `openai` fetching the public
    /// `openai/plugins`: a 502 there failed the clone and paged as an error.
    #[test]
    fn a_credential_that_cannot_reach_the_owner_fetches_anonymously_but_never_pushes() {
        let out_of_reach = || {
            Err(GitHostTokenError::Forbidden {
                actor: Actor::of(POD_USER),
                account: Box::new(
                    moatless_types::source_control::SourceControlAccount::Github {
                        owner: "openai".to_string(),
                        repository: Some("plugins".to_string()),
                    },
                ),
                source: "GitHub App reviewer is not installed on owner openai".into(),
            })
        };
        let Credential::Anonymous { because } =
            host_credential(out_of_reach(), false, "github.com").unwrap()
        else {
            panic!("a fetch out of the credential's reach goes anonymous");
        };
        assert!(because.contains("cannot access"), "{because}");
        assert!(matches!(
            host_credential(out_of_reach(), true, "github.com"),
            Err(GitProxyError::Unauthorized(_))
        ));
        let broken = Err(GitHostTokenError::Broken {
            actor: Actor::of(POD_USER),
            provider: SourceControlProviderKind::Github,
            source: "bad_refresh_token".into(),
        });
        assert!(matches!(
            host_credential(broken, false, "github.com"),
            Err(GitProxyError::Upstream(_))
        ));
    }

    #[test]
    fn an_anonymous_refusal_says_no_credential_was_presented() {
        let anonymous = Upstream {
            credential: Credential::Anonymous {
                because: "user-1 has not connected github".to_string(),
            },
            ..upstream()
        };
        let refusal = refusal_message(&anonymous, None);
        assert!(
            refusal.contains("has no github.com token for it (user-1 has not connected github)"),
            "{refusal}"
        );
        assert!(refusal.contains("fetched anonymously"), "{refusal}");
    }

    #[test]
    fn a_refusal_without_a_login_names_the_user_id() {
        let refusal = refusal_message(&upstream(), None);

        assert!(refusal.contains("Moatless user user-1, this task's run-as identity"));
    }

    #[test]
    fn every_provider_the_row_names_resolves_to_its_own_host() {
        let forgejo = repository(Scope::User, None);
        assert_eq!(git_host_repo(&forgejo).unwrap().host(), "git.example.com");

        let mut github = repository(Scope::User, None);
        github.provider = Some(SourceControlProviderKind::Github);
        github.remote = Some(moatless_workspace_types::repository::RepositoryRemote {
            url: "https://github.com/owner/repo.git".to_string(),
            host_repo: Some(SourceControlRepo::github("owner", "repo")),
        });
        let repo = git_host_repo(&github).expect("a GitHub row resolves");
        assert_eq!(repo.host(), "github.com");
        assert_eq!(repo.owner(), "owner");
    }

    #[test]
    fn a_github_path_resolves_to_the_repository_it_names() {
        let repo = github_repo("soaplabs", "moatless.git").expect("a plain path resolves");
        assert_eq!((repo.owner(), repo.name()), ("soaplabs", "moatless"));
        assert_eq!(
            github_repo("soaplabs", ".github").unwrap().name(),
            ".github"
        );
        // An Enterprise Managed User login.
        assert_eq!(
            github_repo("alice_acme", "repo").unwrap().owner(),
            "alice_acme"
        );
    }

    #[test]
    fn a_github_path_that_would_leave_the_repository_resolves_to_nothing() {
        for (owner, name) in [
            ("..", "repo"),
            ("owner", ".."),
            ("owner", ".git"),
            ("owner", "a%2Fb"),
            ("", "repo"),
            ("own er", "repo"),
            ("owner", "repo?x"),
        ] {
            assert!(github_repo(owner, name).is_none(), "{owner}/{name}");
        }
    }

    #[test]
    fn a_gitlab_path_keeps_its_nested_groups_and_refuses_one_that_would_leave_the_host() {
        let repo = gitlab_repo("GitLab.com", "group/sub/project.git").unwrap();
        assert_eq!(
            (repo.host(), repo.owner(), repo.name()),
            ("gitlab.com", "group/sub", "project")
        );
        let upstream = Upstream::new(
            &repo,
            Credential::Token("t".to_string()),
            &Actor::of("user-1"),
            SandboxScope {
                attribution: Default::default(),
                sandbox: "sandbox-1".to_string(),
                token_user: "user-1".to_string(),
                user: "user-1".to_string(),
                workspace: "ws_1".to_string(),
                run_as: None,
                task: None,
            },
        );
        assert_eq!(upstream.username, "oauth2");
        assert_eq!(
            upstream.base_url,
            "https://gitlab.com/group/sub/project.git"
        );
        for (host, path) in [
            ("gitlab.com", "project"),
            ("gitlab.com", "group/../project"),
            ("gitlab.com", "group/.git"),
            ("gitlab.com", "group/a%2Fb"),
            ("gitlab.com:8443", "group/project"),
            ("user@gitlab.com", "group/project"),
            ("localhost", "group/project"),
            ("gitlab..com", "group/project"),
        ] {
            assert!(gitlab_repo(host, path).is_none(), "{host} {path}");
        }
    }

    fn placed_on(
        provider: SourceControlProviderKind,
        host: &str,
    ) -> moatless_workspace_ports::RepoPlacement {
        let mut placed = repository(Scope::Global, None);
        placed.provider = Some(provider);
        placed.remote = Some(moatless_workspace_types::repository::RepositoryRemote {
            url: format!("https://{host}/group/project.git"),
            host_repo: Some(SourceControlRepo::new(provider, host, "group", "project")),
        });
        moatless_workspace_ports::RepoPlacement {
            repository_id: format!("repo-{host}"),
            branch: None,
            mount_name: None,
            is_primary: false,
            position: 0,
            repository: Some(placed),
        }
    }

    /// A placed host admits only its own provider: a Forgejo token never goes
    /// to a host the Workspace places as GitLab.
    #[tokio::test]
    async fn a_host_is_placed_only_for_the_provider_the_workspace_places_it_as() {
        let placements = vec![
            placed_on(SourceControlProviderKind::Gitlab, "gitlab.example.com"),
            placed_on(SourceControlProviderKind::Forgejo, "git.example.com"),
            moatless_workspace_ports::RepoPlacement {
                repository: Some(repository(Scope::Global, None)),
                ..placed_on(SourceControlProviderKind::Github, "github.com")
            },
        ];
        let mut workspaces = MockWorkspaceResolver::new();
        workspaces
            .expect_placements()
            .returning(move |_| Ok(placements.clone()));
        let workspaces: Arc<dyn WorkspaceResolver> = Arc::new(workspaces);
        let gitlab = |host| gitlab_repo(host, "group/project").unwrap();
        let forgejo = |host| forgejo_repo(host, "group", "project").unwrap();
        for (repo, placed) in [
            (gitlab("gitlab.example.com"), true),
            (gitlab("GitLab.Example.com"), true),
            (gitlab("git.example.com"), false),
            (gitlab("attacker.example.com"), false),
            (forgejo("git.example.com"), true),
            (forgejo("Git.Example.com"), true),
            (forgejo("gitlab.example.com"), false),
            (forgejo("attacker.example.com"), false),
        ] {
            assert_eq!(
                host_placed(&workspaces, "ws_1", &repo).await.unwrap(),
                placed,
                "{:?} {}",
                repo.provider(),
                repo.host()
            );
        }
    }

    /// A sandbox may register a GitLab repository on any host, and the run-as
    /// identity's GitLab token is the same for each.
    #[test]
    fn a_gitlab_token_goes_only_to_gitlab_com_or_a_host_placed_as_gitlab() {
        let placements = [
            placed_on(SourceControlProviderKind::Gitlab, "gitlab.example.com"),
            placed_on(SourceControlProviderKind::Forgejo, "git.example.com"),
        ];
        let on = |provider, host| SourceControlRepo::new(provider, host, "group", "project");
        for (host, admitted) in [
            ("gitlab.com", true),
            ("gitlab.example.com", true),
            ("GitLab.Example.com", true),
            ("git.example.com", false),
            ("gitlab.com:8443", false),
            ("gitlab.com.attacker.example", false),
            ("attacker.example", false),
        ] {
            let repo = on(SourceControlProviderKind::Gitlab, host);
            assert_eq!(gitlab_host_admitted(&repo, &placements), admitted, "{host}");
        }
        // Their credentials are keyed by host, so none leaves the one it is for.
        let forgejo = on(SourceControlProviderKind::Forgejo, "elsewhere.example");
        assert!(gitlab_host_admitted(&forgejo, &placements));
        let github = SourceControlRepo::github("owner", "repo");
        assert!(gitlab_host_admitted(&github, &[]));
    }

    #[test]
    fn a_forgejo_path_names_one_repository_and_refuses_one_that_would_leave_the_host() {
        let repo = forgejo_repo(
            "Git.Staging.Example.com",
            "config-dev",
            "config-baseline.git",
        )
        .unwrap();
        assert_eq!(
            (repo.host(), repo.owner(), repo.name()),
            ("git.staging.example.com", "config-dev", "config-baseline")
        );
        assert_eq!(
            repo.credential_account(),
            SourceControlAccount::Forgejo {
                host: "git.staging.example.com".to_string()
            }
        );
        for (host, owner, name) in [
            ("git.example.com", "..", "repo"),
            ("git.example.com", "owner", ".git"),
            ("git.example.com", "a%2Fb", "repo"),
            ("git.example.com:3000", "owner", "repo"),
            ("user@git.example.com", "owner", "repo"),
            ("localhost", "owner", "repo"),
        ] {
            assert!(
                forgejo_repo(host, owner, name).is_none(),
                "{host} {owner}/{name}"
            );
        }
    }

    #[test]
    fn a_row_with_no_provider_or_an_unparsable_remote_resolves_to_nothing() {
        let mut untagged = repository(Scope::User, None);
        untagged.provider = None;
        untagged.remote.as_mut().unwrap().host_repo = None;
        assert!(git_host_repo(&untagged).is_none());

        let mut unparsable = repository(Scope::User, None);
        unparsable.remote = Some(moatless_workspace_types::repository::RepositoryRemote {
            url: "https://git.example.com/repo.git".to_string(),
            host_repo: None,
        });
        assert!(git_host_repo(&unparsable).is_none());
    }

    #[tokio::test]
    async fn a_fetch_is_logged_on_its_first_round_only() {
        let proxy = proxy(1);
        assert!(proxy.first_round("sb-1 aaa bbb").await);
        assert!(!proxy.first_round("sb-1 aaa bbb").await, "a later round");
        assert!(proxy.first_round("sb-1 aaa").await, "another fetch");
    }

    /// A proxy whose sandbox row is unreadable, so a token that passes every
    /// check fails on the read with `Upstream`.
    pub(in crate::git_proxy) fn proxy(generation: i64) -> GitProxy {
        proxy_over(
            generation,
            Arc::new(MockWorkspaceResolver::new()),
            Arc::new(MockGitHostTokenIssuer::new()),
        )
    }

    /// [`proxy`] whose policy only logs, over `workspaces`' placements.
    pub(in crate::git_proxy) fn proxy_over(
        generation: i64,
        workspaces: Arc<dyn WorkspaceResolver>,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    ) -> GitProxy {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .unwrap();
        GitProxy::new(
            Arc::new(SandboxCallers::new(
                moatless_sandbox_control::compose::sandbox_graph(pool).sandbox_ingress(),
                Arc::new(StaticTokenGenerations::one(
                    "sandbox-1",
                    generation,
                    POD_USER,
                )),
                Some(SECRET.into()),
            )),
            workspaces.clone(),
            Arc::new(MockRepositoryReader::new()),
            Arc::new(MockCommitIdentity::new()),
            git_host_tokens,
            crate::source_control_policy::test_support::policy(
                moatless_core::proxy_rules::ProxyPolicyMode::Log,
                workspaces,
                None,
            ),
            moatless_core::config::HttpConfig::default().git_proxy,
        )
    }

    #[tokio::test]
    async fn a_token_from_an_older_generation_is_refused() {
        let proxy = proxy(2);
        let superseded =
            generate_user_auth_token("user-1", "user", "sandbox-1", 1, &SECRET.into(), 600)
                .unwrap();
        let refused = proxy
            .resolve("repo-1", &superseded, false)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(refused, GitProxyError::Unauthorized(_)),
            "{refused}"
        );
        let refused = proxy
            .resolve_github("acme", "widgets", &superseded, false)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(refused, GitProxyError::Unauthorized(_)),
            "{refused}"
        );

        let current =
            generate_user_auth_token("user-1", "user", "sandbox-1", 2, &SECRET.into(), 600)
                .unwrap();
        let past_the_check = proxy
            .resolve("repo-1", &current, false)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(past_the_check, GitProxyError::Upstream(_)),
            "{past_the_check}"
        );
    }

    fn issuer(
        answer: fn() -> Result<Option<AppWriteToken>, GitHostTokenError>,
    ) -> SourceControlDrivers {
        let mut issuer = MockGitHostTokenIssuer::new();
        issuer
            .expect_github_app_write()
            .returning(move |_, _, _| answer());
        drivers(Arc::new(issuer))
    }

    /// GitHub's and GitLab's drivers over `issuer`, built with no network call.
    fn drivers(issuer: Arc<dyn GitHostTokenIssuer>) -> SourceControlDrivers {
        let timeouts = moatless_core::config::HttpConfig::default().git_content;
        SourceControlDrivers::new([
            Arc::new(moatless_source_control_github::GithubDriverFactory::new(
                "http://127.0.0.1:1".to_string(),
                timeouts,
                timeouts.total,
                issuer.clone(),
            )) as Arc<dyn moatless_ports::source_control::DriverFactory>,
            Arc::new(moatless_source_control_gitlab::GitlabDriverFactory::new(
                timeouts, issuer,
            )),
        ])
    }

    #[tokio::test]
    async fn a_github_push_presents_the_app_token() {
        let drivers = issuer(|| {
            Ok(Some(AppWriteToken {
                token: "ghs_app".to_string(),
            }))
        });
        let repo = SourceControlRepo::github("acme", "widgets");
        let token = bot_push_token(Some(&drivers), &Actor::of("user-1"), &repo, true).await;
        assert_eq!(token.unwrap().as_deref(), Some("ghs_app"));
    }

    #[tokio::test]
    async fn a_push_without_an_app_token_falls_back_to_the_run_as_token() {
        let repo = SourceControlRepo::github("acme", "widgets");
        let not_app = issuer(|| Ok(None));
        assert_eq!(
            bot_push_token(Some(&not_app), &Actor::of("user-1"), &repo, true)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            bot_push_token(None, &Actor::of("user-1"), &repo, true)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_push_by_a_driver_below_write_access_is_refused() {
        let repo = SourceControlRepo::github("acme", "widgets");
        let below_write = issuer(|| {
            Err(GitHostTokenError::Forbidden {
                actor: Actor::of("user-1"),
                account: Box::new(SourceControlAccount::Github {
                    owner: "acme".to_string(),
                    repository: Some("widgets".to_string()),
                }),
                source: "read only".into(),
            })
        });
        let refused = bot_push_token(Some(&below_write), &Actor::of("user-1"), &repo, true)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, GitProxyError::Unauthorized(_)),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn a_fetch_never_asks_for_an_app_token() {
        let drivers = drivers(Arc::new(MockGitHostTokenIssuer::new()));
        let repo = SourceControlRepo::github("acme", "widgets");
        assert_eq!(
            bot_push_token(Some(&drivers), &Actor::of("user-1"), &repo, false)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_gitlab_push_never_asks_for_an_app_token() {
        let drivers = drivers(Arc::new(MockGitHostTokenIssuer::new()));
        let repo = SourceControlRepo::new(
            SourceControlProviderKind::Gitlab,
            "gitlab.com",
            "acme",
            "widgets",
        );
        assert_eq!(
            bot_push_token(Some(&drivers), &Actor::of("user-1"), &repo, true)
                .await
                .unwrap(),
            None
        );
    }
}
