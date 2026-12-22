//! Git configuration and repository cloning.
//!
//! Provider-agnostic: the git identity/credential-helper wiring follows the
//! pod's own `GIT_PROVIDER`, while each of the workspace's checkouts
//! ([`Config::repos`]) clones with the token for its own provider.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use moatless_types::http::HttpTimeouts;
use moatless_workspace_types::repository::GITLAB_HOST;
use moatless_workspace_types::workspace::RepoCheckout;
pub(crate) use moatless_workspace_types::workspace::github_remote_config;
use tokio::net::TcpStream;
use tokio::process::Command;
use tracing::{info, warn};

use crate::config::Config;
use crate::credentials::broker::BROKER_HELPER_PATH;
use crate::git_command;

/// Configure git authentication: the broker-backed credential helper for the
/// backend's git proxy, every github.com URL routed through that proxy, and
/// the git identity (from `gh api user` on GitHub).
pub async fn configure_git(config: &Config, credentials: &GitCredentials) -> Result<(), String> {
    let is_github = config.git_provider == "github";
    let proxy_origin = config.backend_api_origin();

    // Ahead of the no-token exit below, which a pod holding only proxied repos
    // would otherwise take before reaching this.
    if let Some(origin) = &proxy_origin {
        wire_broker_git_helper(origin).await;
        abort_stalled_proxy_requests(origin).await;
    }
    route_gitlab_through_proxy(config).await;

    if !is_github && credentials.get(GIT_TOKEN).is_none() && proxy_origin.is_none() {
        info!(provider = %config.git_provider, "No git token set — skipping the provider helper and the git identity");
        return Ok(());
    }

    let user_name = credentials.get("GIT_USER_NAME");
    let user_email = credentials.get("GIT_USER_EMAIL");

    // Try to resolve user info from GitHub API
    if is_github && (user_name.is_none() || user_email.is_none()) {
        match resolve_github_user().await {
            Ok((name, email)) => {
                if user_name.is_none()
                    && let Some(ref n) = name
                {
                    run_git(
                        &mut git_command::plain().into(),
                        &["config", "--global", "user.name", n],
                    )
                    .await?;
                }
                if user_email.is_none()
                    && let Some(ref e) = email
                {
                    run_git(
                        &mut git_command::plain().into(),
                        &["config", "--global", "user.email", e],
                    )
                    .await?;
                }
            }
            Err(e) => {
                warn!(error = %e, "Failed to resolve GitHub user info");
            }
        }
    }

    if let Some(ref name) = user_name {
        run_git(
            &mut git_command::plain().into(),
            &["config", "--global", "user.name", name],
        )
        .await?;
    }
    if let Some(ref email) = user_email {
        run_git(
            &mut git_command::plain().into(),
            &["config", "--global", "user.email", email],
        )
        .await?;
    }

    // For non-GitHub providers, set a fallback user if nothing was configured.
    if !is_github && user_name.is_none() && user_email.is_none() {
        let _ = run_git(
            &mut git_command::plain().into(),
            &["config", "--global", "user.name", "Moatless Agent"],
        )
        .await;
        let _ = run_git(
            &mut git_command::plain().into(),
            &["config", "--global", "user.email", "agent@moatless.ai"],
        )
        .await;
    }

    info!(provider = %config.git_provider, "Git authentication configured");
    Ok(())
}

/// How long an agent's fetch or push through the backend may receive nothing.
/// Under the 2-minute limit agent shells kill a command at, so git's error,
/// naming the backend URL, arrives first; above the clone's 30s, since a push
/// waits on the host's hooks.
const PROXY_STALL_SECS: u64 = 60;

/// The `git config` keys making git abandon a request to `origin` that moves
/// under 1 KiB/s for `stall_secs`. Covers waiting for the response headers, so
/// a backend that accepts and never answers fails too; a refused or
/// unreachable one fails on its own.
pub(crate) fn proxy_stall_settings(origin: &str, stall_secs: u64) -> [(String, String); 2] {
    [
        (format!("http.{origin}.lowSpeedLimit"), "1000".to_string()),
        (
            format!("http.{origin}.lowSpeedTime"),
            stall_secs.to_string(),
        ),
    ]
}

/// Bound every git request to the backend proxy by [`PROXY_STALL_SECS`]; only
/// the init clone sets its own limit.
async fn abort_stalled_proxy_requests(origin: &str) {
    for (key, value) in proxy_stall_settings(origin, PROXY_STALL_SECS) {
        if let Err(e) = run_git(
            &mut git_command::plain().into(),
            &["config", "--global", &key, &value],
        )
        .await
        {
            warn!(error = %e, key, "Failed to bound git requests to the backend proxy");
        }
    }
}

/// The remote helper `docker/git-remote-github.sh` is installed as, which git
/// runs for every `git+https://` URL.
pub const GITHUB_REMOTE_HELPER_PATH: &str = "/usr/local/bin/git-remote-git+https";

/// The scheme every github.com URL is rewritten to, which only
/// [`GITHUB_REMOTE_HELPER_PATH`] serves.
const GITHUB_HELPER_BASE: &str = "git+https://github.com/";

/// Route every github.com fetch and push through the backend git proxy, so the
/// pod needs no GitHub token, `git@github.com:` URLs included. Rewrites to
/// [`GITHUB_HELPER_BASE`] rather than the proxy URL, which `gh` refuses.
///
/// Fails when a proxied GitHub repository cannot be routed: a push around the
/// proxy is recorded for no Task, so its webhook echoes back to the maker.
pub async fn route_github_through_proxy(config: &Config) -> Result<(), String> {
    let required = !config.github_upstreams.is_empty();
    if !Path::new(GITHUB_REMOTE_HELPER_PATH).exists() {
        if required {
            return Err(format!(
                "GitHub remote helper {GITHUB_REMOTE_HELPER_PATH} is missing"
            ));
        }
        info!(
            path = GITHUB_REMOTE_HELPER_PATH,
            "GitHub remote helper not present — github.com URLs reach GitHub directly"
        );
        return Ok(());
    }
    let Some(settings) = github_proxy_settings(config) else {
        info!("No backend URL — github.com URLs reach GitHub directly");
        return Ok(());
    };
    for (key, value) in &settings {
        run_git(
            &mut git_command::plain().into(),
            &["config", "--global", key, value],
        )
        .await
        .map_err(|e| format!("Failed to map {key} to the git proxy: {e}"))?;
    }
    let rewrite = format!("url.{GITHUB_HELPER_BASE}.insteadOf");
    // An earlier image rewrote SSH to plain HTTPS; git applies one rewrite, so
    // that one would win over this for `git@github.com:` and skip the proxy.
    let _ = run_git(
        &mut git_command::plain().into(),
        &[
            "config",
            "--global",
            "--unset-all",
            "url.https://github.com/.insteadOf",
        ],
    )
    .await;
    let _ = run_git(
        &mut git_command::plain().into(),
        &["config", "--global", "--unset-all", &rewrite],
    )
    .await;
    for base in ["https://github.com/", "git@github.com:"] {
        run_git(
            &mut git_command::plain().into(),
            &["config", "--global", "--add", &rewrite, base],
        )
        .await
        .map_err(|e| format!("Failed to route {base} through the git proxy: {e}"))?;
    }
    // A submodule fetch runs with `GIT_PROTOCOL_FROM_USER=0`, which refuses an
    // unknown scheme unless it is allowed outright.
    let _ = run_git(
        &mut git_command::plain().into(),
        &["config", "--global", "protocol.git+https.allow", "always"],
    )
    .await;
    info!("Routed github.com through the backend git proxy");
    Ok(())
}

/// `owner` and `repo` of a github.com remote, in any URL form git accepts.
/// `None` for every other host.
pub(crate) fn github_repo_from_url(url: &str) -> Option<(String, String)> {
    let rest = if let Some(rest) = url.strip_prefix("git@github.com:") {
        rest
    } else {
        let scheme_less = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .or_else(|| url.strip_prefix("ssh://git@"))
            .unwrap_or(url);
        // A credential-bearing URL (`https://x-access-token:TOKEN@github.com/…`)
        // carries the host after the last `@`.
        let host_and_path = scheme_less.rsplit_once('@').map_or(scheme_less, |(_, h)| h);
        host_and_path.strip_prefix("github.com/")?
    };

    let path = rest.trim_end_matches('/').trim_end_matches(".git");
    let (owner, name) = path.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some((owner.to_string(), name.to_string()))
}

/// The `git config` keys [`GITHUB_REMOTE_HELPER_PATH`] resolves a GitHub URL
/// with: `moatless-github.proxy`, the proxy's route for any repository, and one
/// `moatless-github.<owner/name>.url` per registered checkout, lowercased as
/// GitHub matches them. `None` with no `BACKEND_API_URL`.
pub(crate) fn github_proxy_settings(config: &Config) -> Option<Vec<(String, String)>> {
    let base = config
        .backend_api_url
        .as_deref()
        .filter(|url| !url.is_empty())?
        .trim_end_matches('/');
    let mut settings = vec![(
        "moatless-github.proxy".to_string(),
        format!("{base}/git/github"),
    )];
    for repo in &config.repos {
        let Some(upstream) = config.github_upstreams.get(&repo.mount_name) else {
            continue;
        };
        let Some((owner, name)) = github_repo_from_url(upstream) else {
            continue;
        };
        settings.push((
            format!(
                "moatless-github.{}/{}.url",
                owner.to_ascii_lowercase(),
                name.to_ascii_lowercase()
            ),
            repo.clone_url.clone(),
        ));
    }
    Some(settings)
}

/// The `url.<base>.insteadOf` key sending gitlab.com to the backend git
/// proxy, and the URL prefixes it rewrites. `None` with no `BACKEND_API_URL`.
pub(crate) fn gitlab_proxy_rewrite(config: &Config) -> Option<(String, [String; 2])> {
    let base = config
        .backend_api_url
        .as_deref()
        .filter(|url| !url.is_empty())?
        .trim_end_matches('/');
    Some((
        format!("url.{base}/git/gitlab/{GITLAB_HOST}/.insteadOf"),
        [
            format!("https://{GITLAB_HOST}/"),
            format!("git@{GITLAB_HOST}:"),
        ],
    ))
}

/// Route every gitlab.com fetch and push through the backend git proxy, which
/// presents the run-as identity's GitLab token, so the pod holds none.
async fn route_gitlab_through_proxy(config: &Config) {
    let Some((rewrite, bases)) = gitlab_proxy_rewrite(config) else {
        return;
    };
    let _ = run_git(
        &mut git_command::plain().into(),
        &["config", "--global", "--unset-all", &rewrite],
    )
    .await;
    for base in &bases {
        if let Err(e) = run_git(
            &mut git_command::plain().into(),
            &["config", "--global", "--add", &rewrite, base],
        )
        .await
        {
            warn!(error = %e, base, "Failed to route GitLab URLs through the git proxy");
        }
    }
    info!("Routed gitlab.com through the backend git proxy");
}

/// The outcome of cloning the workspace's repositories.
pub struct CloneSummary {
    /// Mount names freshly cloned in this pass; empty when every repo was
    /// already on disk.
    pub cloned: Vec<String>,
    /// Whether the *primary* repo was freshly cloned rather than found in
    /// place. When true the pre-restart working tree is gone, which a resuming
    /// agent is told about.
    pub primary_recloned: bool,
}

/// The origins whose URLs carry no credential of their own: the backend,
/// which the broker answers (`credentials::broker::get_git_credential`), and
/// github.com and gitlab.com, which [`route_github_through_proxy`] and
/// [`route_gitlab_through_proxy`] send to it. A credential
/// left in such a URL would outrank both.
pub(crate) fn broker_origins(config: &Config) -> Vec<String> {
    let mut origins = vec![GITHUB_ORIGIN.to_string()];
    if let Some(backend) = config.backend_api_origin() {
        origins.push(format!("https://{GITLAB_HOST}"));
        origins.push(backend);
    }
    origins
}

const GITHUB_ORIGIN: &str = "https://github.com";

/// Strip broker-origin credentials from every git config the sandbox can
/// reach, and move a stale backend origin onto this pod's; see
/// [`super::git_remotes`].
pub async fn scrub_remote_credentials(config: &Config) {
    let answered = broker_origins(config);
    let backend = config.backend_api_origin();
    let origins = super::git_remotes::BrokerOrigins {
        answered: &answered,
        backend: backend.as_deref(),
    };
    super::git_remotes::scrub_workspace(Path::new(&config.workspace_dir), &origins).await;
}

/// Clone every repository the task's workspace names, each into its own dir.
///
/// Uses each repo's own provider token; a dir already holding `.git` is left
/// alone (safe across a restart) unless its fetch or its checkout never
/// finished, and every repo is required, so the first failure aborts.
pub async fn clone_repositories(
    config: &Config,
    credentials: &GitCredentials,
) -> Result<CloneSummary, CloneFailure> {
    let deadline = Instant::now() + CLONE_RETRY_BUDGET;
    let broker_origins = broker_origins(config);
    let mut summary = CloneSummary {
        cloned: Vec::new(),
        primary_recloned: false,
    };
    for repo in &config.repos {
        let dest = repo.dir(&config.workspace_dir);
        // Skip if already cloned. For the primary, the workspace-root check also
        // covers sandboxes whose checkout lives directly in `workspace_dir` on
        // a persistent volume.
        if clone_fetch_incomplete(Path::new(&dest)) {
            // From a snapshot stored before uploads left such a mount out, or a
            // volume a killed clone left it on; git refuses to clone into it.
            info!(mount = %repo.mount_name, "Recloning a clone whose fetch never finished");
            clean_workspace_dir(&dest).await;
        } else if (Path::new(&dest).join(".git").exists() && !checkout_incomplete(&dest).await)
            || (repo.is_primary && Path::new(&config.workspace_dir).join(".git").exists())
        {
            info!(mount = %repo.mount_name, "Repository already cloned, skipping");
            continue;
        }
        let token = clone_token(config, credentials, repo);
        let source = CloneSource {
            token: token.as_deref(),
            github_upstream: config
                .github_upstreams
                .get(&repo.mount_name)
                .map(String::as_str),
            broker_origins: &broker_origins,
            stall_secs: config.clone_stall_secs,
        };
        clone_with_retry(repo, &dest, &source, config.http.git_probe, deadline).await?;
        summary.cloned.push(repo.mount_name.clone());
        summary.primary_recloned |= repo.is_primary;
    }
    Ok(summary)
}

/// A failed clone, and whether another attempt could get past it.
#[derive(Debug)]
pub struct CloneFailure {
    message: String,
    /// Another attempt could get past this: the failure reflects reachability
    /// or the transfer, not the service's verdict on the repo or its
    /// credentials — so init retries instead of reporting a permanent error.
    pub retryable: bool,
}

impl std::fmt::Display for CloneFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The token `repo` may clone with: the task token through the backend proxy,
/// which would reject a provider one, else the provider's own.
fn clone_token(
    config: &Config,
    credentials: &GitCredentials,
    repo: &RepoCheckout,
) -> Option<String> {
    if config.clones_through_proxy(repo) {
        return credentials.task_token.clone();
    }
    credentials.provider_token(&repo.provider, &config.git_provider)
}

/// What one checkout clones with, beyond its own [`RepoCheckout`].
struct CloneSource<'a> {
    /// The [`clone_token`] git falls back to, which the retry probe also
    /// presents: without it the proxy answers 401 and a transfer stall reads
    /// as permanent.
    token: Option<&'a str>,
    /// The GitHub URL a proxied checkout stands in for, recorded as the
    /// [`GITHUB_REMOTE`](moatless_workspace_types::workspace::GITHUB_REMOTE) remote.
    github_upstream: Option<&'a str>,
    /// The origins the credential broker answers ([`broker_origins`]).
    broker_origins: &'a [String],
    /// [`Config::clone_stall_secs`] outside tests.
    stall_secs: u64,
}

impl CloneSource<'_> {
    /// [`Self::token`] for `repo`'s own host. `None` for a URL with no HTTP
    /// origin, which asks for no credential.
    fn clone_token(&self, repo: &RepoCheckout) -> Option<CloneToken> {
        Some(CloneToken {
            origin: super::git_remotes::url_origin(&repo.clone_url)?,
            secret: self.token?.to_string(),
        })
    }
}

/// A token, and the only `scheme://host[:port]` it may be sent to.
struct CloneToken {
    origin: String,
    secret: String,
}

/// Wall-clock ceiling on clone retries, shared by every repo in one pass.
///
/// The deliberate loser of three startup budgets (credential fetch, workspace
/// restore, this): the probe may SIGKILL it mid-backoff since the restore's
/// report matters more, and the container restart is the outer retry.
const CLONE_RETRY_BUDGET: Duration = Duration::from_secs(45);

/// Longest single backoff between clone attempts.
const MAX_CLONE_RETRY_DELAY: Duration = Duration::from_secs(8);

/// Clone one repo, retrying while [`failure_is_retryable`] holds and
/// `deadline` allows.
///
/// Any other failure is the repo's own, so this returns at once — retrying a
/// 404 only burns the startup budget.
async fn clone_with_retry(
    repo: &RepoCheckout,
    dest: &str,
    source: &CloneSource<'_>,
    probe: HttpTimeouts,
    deadline: Instant,
) -> Result<(), CloneFailure> {
    let started = Instant::now();
    let mut delay = Duration::from_secs(2);
    let mut attempts = 0u32;
    let mut target = std::borrow::Cow::Borrowed(repo);
    let mut new_branch: Option<&str> = None;
    loop {
        attempts += 1;
        let mut attempt = if checkout_incomplete(dest).await {
            info!(mount = %repo.mount_name, "Finishing the checkout of an earlier clone");
            finish_checkout(&target, dest, source).await
        } else {
            clone_checkout(&target, dest, source).await
        };
        if let (Ok(()), Some(branch)) = (&attempt, new_branch) {
            attempt = start_branch(dest, branch).await;
        }
        let error = match attempt {
            Ok(()) => {
                info!(
                    mount = %repo.mount_name,
                    attempts,
                    duration_ms = started.elapsed().as_millis(),
                    "Repository ready"
                );
                return Ok(());
            }
            Err(e) => e,
        };
        let message = format!("{} ({}): {error}", repo.mount_name, repo.clone_url);

        if !failure_is_retryable(&target, source.token, probe).await {
            if let Some(branch) = missing_branch(repo, source.token, probe)
                .await
                .filter(|_| new_branch.is_none())
            {
                warn!(
                    mount = %repo.mount_name,
                    branch,
                    "Requested branch is not on the remote; starting it from the default branch"
                );
                new_branch = Some(branch);
                target = std::borrow::Cow::Owned(RepoCheckout {
                    branch: None,
                    ..repo.clone()
                });
                clean_workspace_dir(dest).await;
                continue;
            }
            return Err(CloneFailure {
                message,
                retryable: false,
            });
        }

        // Stop once the next backoff would spend the rest of the budget: sleeping
        // to the deadline only to start an attempt with no time left is how the
        // startup probe gets to SIGKILL this mid-clone, taking the error with it.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= delay {
            return Err(CloneFailure {
                message,
                retryable: true,
            });
        }

        warn!(
            mount = %repo.mount_name,
            error = %error,
            retry_in_secs = delay.as_secs(),
            "Clone failed on a condition another attempt could get past — retrying"
        );
        // git refuses to clone into a non-empty directory, so whatever the
        // failed attempt left behind has to go before the next one, unless
        // only its checkout failed: the next attempt finishes that instead.
        if !checkout_incomplete(dest).await {
            clean_workspace_dir(dest).await;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(MAX_CLONE_RETRY_DELAY);
    }
}

/// Whether `dest` holds a clone whose checkout never completed: `HEAD` names a
/// commit, but no index was written.
///
/// What git leaves after `Clone succeeded, but checkout failed`, such as a
/// blobless clone whose blob fetch stalled. An unborn `HEAD` deliberately does
/// not count: that may be a repository with no commits yet and work in it.
async fn checkout_incomplete(dest: &str) -> bool {
    let git_dir = Path::new(dest).join(".git");
    if !git_dir.is_dir() || git_dir.join("index").exists() {
        return false;
    }
    let Ok(mut command) = git_command::for_checkout(dest).await else {
        return false;
    };
    command
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// Whether `dir` holds a clone stopped before its fetch wrote a ref: `.git`
/// has no ref or index, and `dir` nothing else.
///
/// Snapshots skip it and init reclones it. Any commit, stash, staged or
/// untracked file fails this, which an unborn `HEAD` alone would not.
pub(crate) fn clone_fetch_incomplete(dir: &Path) -> bool {
    let git_dir = dir.join(".git");
    let head_names_branch =
        std::fs::read_to_string(git_dir.join("HEAD")).is_ok_and(|head| head.starts_with("ref: "));
    // A reftable `.git` keeps its refs where this cannot see them.
    if !head_names_branch
        || ["index", "packed-refs", "reftable"]
            .iter()
            .any(|name| git_dir.join(name).exists())
        || holds_a_file(&git_dir.join("refs"))
    {
        return false;
    }
    std::fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == ".git"))
    })
}

/// Whether anything but a directory sits under `dir`.
fn holds_a_file(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => holds_a_file(&path),
            // An unreadable entry counts too, so the mount is kept.
            _ => true,
        }
    })
}

/// Write the index and working tree of a [`checkout_incomplete`] clone,
/// fetching the blobs it lacks from its promisor remote.
async fn finish_checkout(
    repo: &RepoCheckout,
    dest: &str,
    source: &CloneSource<'_>,
) -> Result<(), String> {
    // A checkout killed by the startup probe leaves its lock, failing every
    // reset with "File exists"; nothing else runs git in `dest` during init.
    let _ = tokio::fs::remove_file(Path::new(dest).join(".git/index.lock")).await;
    run_clone(
        checkout_git(dest).await?,
        &["reset", "--hard", "--quiet", "HEAD"],
        source.clone_token(repo).as_ref(),
        source.stall_secs,
    )
    .await
    .map_err(|e| format!("finishing the checkout failed: {e}"))
}

/// Whether a failed clone is worth another attempt.
///
/// Two measured signals, never git's stderr: the service's advertisement for
/// this repo, and whether the host answers a TCP connect.
async fn failure_is_retryable(
    repo: &RepoCheckout,
    token: Option<&str>,
    probe: HttpTimeouts,
) -> bool {
    // A 5xx is the service's own outage; a 2xx advertising the branch leaves
    // only the transfer to blame (e.g. GitHub cancelling mid-pack). Only ever
    // promotes a failure: a 4xx falls through to reachability, so a
    // differently-answering endpoint can't make a working repo permanent.
    if let Some(advertisement) = repo_advertisement(repo, token, probe).await {
        if advertisement.status.is_server_error() {
            return true;
        }
        let branch = repo.branch.as_deref().filter(|b| !b.is_empty());
        if advertisement.status.is_success()
            && advertisement.is_upload_pack()
            && branch.is_none_or(|branch| advertisement.names_ref(branch))
        {
            return true;
        }
    }
    !host_reachable(&repo.clone_url, probe).await
}

/// The branch `repo` asks for when the service answers for the repo but lists
/// no such branch or tag, as for a branch the task is meant to start.
///
/// `None` when the service could not be read: an unread advertisement proves
/// nothing, so the clone failure stays permanent rather than forking a fresh
/// branch off a repo that may be the wrong one.
async fn missing_branch<'r>(
    repo: &'r RepoCheckout,
    token: Option<&str>,
    probe: HttpTimeouts,
) -> Option<&'r str> {
    let branch = repo.branch.as_deref().filter(|b| !b.is_empty())?;
    let advertisement = repo_advertisement(repo, token, probe).await?;
    (advertisement.status.is_success()
        && advertisement.is_upload_pack()
        && !advertisement.names_ref(branch))
    .then_some(branch)
}

/// Create and check out `branch` at the clone's `HEAD`, the remote's default
/// branch. It gets no upstream: the agent's first push sets one.
async fn start_branch(dest: &str, branch: &str) -> Result<(), String> {
    run_git(
        &mut checkout_git(dest).await?,
        &["checkout", "--quiet", "-b", branch],
    )
    .await
    .map_err(|e| format!("starting branch {branch} failed: {e}"))
}

/// What `GET <repo>/info/refs?service=git-upload-pack` answered.
struct RepoAdvertisement {
    status: reqwest::StatusCode,
    /// The `info/refs` body: one pkt-line per ref, or empty when the body
    /// could not be read.
    body: String,
}

impl RepoAdvertisement {
    /// Whether the body is git's ref list, which opens with the
    /// `# service=git-upload-pack` line, rather than an SSO login page a
    /// redirect landed on with a 200.
    fn is_upload_pack(&self) -> bool {
        self.body.starts_with("001e# service=git-upload-pack")
    }

    /// Whether the advertisement lists `name` as a branch or a tag, the two
    /// kinds `git clone --branch` accepts.
    fn names_ref(&self, name: &str) -> bool {
        let wanted = [format!("refs/heads/{name}"), format!("refs/tags/{name}")];
        self.body.lines().any(|line| {
            // A ref line is `<len><oid> <ref>`, optionally followed by `\0`
            // and the capability list on the first one.
            let line = line.split('\0').next().unwrap_or(line);
            line.rsplit_once(' ')
                .is_some_and(|(_, refname)| wanted.iter().any(|w| w == refname))
        })
    }
}

/// The repo's [`RepoAdvertisement`], or `None` when there is nothing to ask:
/// a request that never completed.
async fn repo_advertisement(
    repo: &RepoCheckout,
    token: Option<&str>,
    probe: HttpTimeouts,
) -> Option<RepoAdvertisement> {
    let base = repo
        .clone_url
        .trim_end_matches('/')
        .trim_end_matches(".git");
    #[expect(
        clippy::disallowed_methods,
        reason = "sets the timeouts `Config::http` holds"
    )]
    let client = reqwest::Client::builder()
        .connect_timeout(probe.connect)
        .timeout(probe.total)
        .build()
        .ok()?;
    let mut request = client.get(format!("{base}/info/refs?service=git-upload-pack"));
    if let Some(token) = token {
        request = request.basic_auth("x-access-token", Some(token));
    }
    let response = request.send().await.ok()?;
    let status = response.status();
    let body = response.text().await.unwrap_or_else(|error| {
        warn!(mount = %repo.mount_name, %error, "Could not read the repo's ref advertisement");
        String::new()
    });
    Some(RepoAdvertisement { status, body })
}

/// Whether the pod can currently reach the host `clone_url` points at.
///
/// Probes the resolver and TCP directly since git exits 128 for every fatal
/// error; a URL with no host to probe answers `true`, leaving the clone failure
/// to stand on its own.
async fn host_reachable(clone_url: &str, probe: HttpTimeouts) -> bool {
    let Some((host, port)) = clone_host_port(clone_url) else {
        return true;
    };
    let walk = async {
        // Every resolved address counts, not just the first: a pod with no IPv6
        // route reaches a dual-stack host only on the A record it is handed
        // second, and calling that host unreachable would send a genuine 404
        // into a crash loop. `probe.total` bounds the walk as a whole.
        for addr in tokio::net::lookup_host((host.as_str(), port)).await.ok()? {
            if TcpStream::connect(addr).await.is_ok() {
                return Some(());
            }
        }
        None
    };
    matches!(tokio::time::timeout(probe.total, walk).await, Ok(Some(())))
}

/// Host and port to probe for a clone URL: the scheme's default port unless the
/// URL names its own.
fn clone_host_port(clone_url: &str) -> Option<(String, u16)> {
    let (rest, default_port) = if let Some(rest) = clone_url.strip_prefix("https://") {
        (rest, 443)
    } else {
        // `None` for a local path or anything else with no host of its own.
        (clone_url.strip_prefix("http://")?, 80)
    };

    // Cut the path first, then drop any userinfo an injected token left in
    // front.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if authority.is_empty() {
        return None;
    }

    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            Some((host.to_string(), port.parse().unwrap_or(default_port)))
        }
        _ => Some((authority.to_string(), default_port)),
    }
}

/// Fetch blobs on demand instead of shallowing the clone.
///
/// Deliberately not `--depth 1`, which implies `--single-branch`: the
/// `remote.origin.fetch` that writes covers the clone branch alone, so a
/// feature branch gets no remote-tracking ref (`git push --force-with-lease`
/// is rejected `stale info`) and `origin/main...HEAD` has no merge base.
const CLONE_FILTER: &str = "--filter=blob:none";

/// `git clone` arguments for one checkout, blobless and with every branch.
///
/// `--` closes the option list: nothing validates a stored `remote_url`, so a
/// row starting one with `-` would otherwise arrive here as a flag.
fn git_clone_args<'a>(url: &'a str, dest: &'a str, branch: Option<&'a str>) -> Vec<&'a str> {
    let mut args = vec!["clone", CLONE_FILTER];
    if let Some(branch) = branch {
        args.push("--branch");
        args.push(branch);
    }
    args.push("--");
    args.push(url);
    args.push(dest);
    args
}

/// Clone one repository into `dest`.
///
/// A repo whose origin the broker answers clones from its plain URL, so the
/// token never lands in `origin`; any other HTTPS repo clones with its
/// provider token in the URL, since no helper would answer its host later.
async fn clone_checkout(
    repo: &RepoCheckout,
    dest: &str,
    source: &CloneSource<'_>,
) -> Result<(), String> {
    let clone_url = &repo.clone_url;

    let branch = repo.branch.as_deref().filter(|b| !b.is_empty());

    info!(
        url = %clone_url,
        provider = %repo.provider,
        mount = %repo.mount_name,
        branch = ?branch,
        "Cloning repository"
    );

    let token = source.token;
    let broker_answers = super::git_remotes::url_origin(clone_url).is_some_and(|origin| {
        source
            .broker_origins
            .iter()
            .any(|known| known.eq_ignore_ascii_case(&origin))
    });
    if broker_answers {
        // Never fall back to a token in the URL: it outranks the broker's
        // helper and keeps being sent after it expires.
        let github_remote = source.github_upstream.map(github_remote_config);
        let mut git_args = git_clone_args(clone_url, dest, branch);
        for setting in github_remote.iter().flatten() {
            git_args.insert(1, setting);
            git_args.insert(1, "--config");
        }
        return match run_clone(
            git_command::plain().into(),
            &git_args,
            source.clone_token(repo).as_ref(),
            source.stall_secs,
        )
        .await
        {
            Ok(()) => {
                info!("Repository cloned successfully through the credential broker");
                Ok(())
            }
            Err(e) => Err(format!("git clone failed: {e}")),
        };
    }

    // Try git clone with the token for *this* repo's provider (works for all
    // providers), so a workspace mixing e.g. a GitHub and a GitLab repo
    // authenticates each with the right credential.
    if let Some(token) = token {
        let auth_url = inject_token_into_url(clone_url, token);
        let git_args = git_clone_args(&auth_url, dest, branch);
        match run_clone(
            git_command::plain().into(),
            &git_args,
            None,
            source.stall_secs,
        )
        .await
        {
            Ok(()) => {
                info!("Repository cloned successfully with token auth");
                return Ok(());
            }
            // `clone_with_retry` finishes it, rather than a plain clone failing auth.
            Err(e) if checkout_incomplete(dest).await => {
                return Err(format!("the checkout after a token clone failed: {e}"));
            }
            Err(e) => {
                warn!(error = %e, "git clone with token failed, trying without auth");
                clean_workspace_dir(dest).await;
            }
        }
    }

    // Last resort: plain git clone (works for public repos)
    let git_args = git_clone_args(clone_url, dest, branch);
    match run_clone(
        git_command::plain().into(),
        &git_args,
        None,
        source.stall_secs,
    )
    .await
    {
        Ok(()) => {
            info!("Repository cloned successfully (plain git clone)");
            Ok(())
        }
        Err(e) => Err(format!("All clone methods failed. Last error: {e}")),
    }
}

pub(crate) use moatless_types::credential_key::GIT_TOKEN;

/// The git keys of one credential fetch: provider tokens, `GIT_TOKEN` and the
/// author identity.
///
/// Handed to [`configure_git`] and [`clone_repositories`] rather than exported
/// into the process env, where a value would freeze at spawn time.
#[derive(Clone, Debug, Default)]
pub struct GitCredentials {
    values: HashMap<String, String>,
    /// The pod's task token, which the backend git proxy authenticates.
    task_token: Option<String>,
}

impl GitCredentials {
    const KEYS: [&str; 4] = ["GITLAB_TOKEN", GIT_TOKEN, "GIT_USER_NAME", "GIT_USER_EMAIL"];

    /// Keep the git keys of a fetched credential map, dropping empty values.
    pub fn from_credentials(credentials: &HashMap<String, String>) -> Self {
        Self {
            values: Self::KEYS
                .iter()
                .filter_map(|key| {
                    let value = credentials.get(*key).filter(|value| !value.is_empty())?;
                    Some(((*key).to_string(), value.clone()))
                })
                .collect(),
            task_token: None,
        }
    }

    /// Attach the task token a proxied checkout clones with.
    #[must_use]
    pub fn with_task_token(mut self, task_token: Option<String>) -> Self {
        self.task_token = task_token.filter(|token| !token.is_empty());
        self
    }

    fn get(&self, key: &str) -> Option<String> {
        self.values.get(key).cloned()
    }

    /// One provider's clone token: GitLab's alone, since GitHub and Forgejo
    /// clone through the backend proxy. `GIT_TOKEN` backs a checkout only when
    /// it matches the *pod's own* provider, never lending it to a foreign host.
    ///
    /// Callers ask only for a checkout that does not clone through the backend
    /// proxy ([`Config::clones_through_proxy`]).
    fn provider_token(&self, provider: &str, pod_provider: &str) -> Option<String> {
        if provider != "gitlab" {
            return None;
        }
        self.get("GITLAB_TOKEN").or_else(|| {
            if provider == pod_provider {
                self.get(GIT_TOKEN)
            } else {
                None
            }
        })
    }
}

/// Remove the workspace directory's contents but keep the directory itself.
///
/// Needed between clone fallback attempts: leftover `.git/` from a failed clone
/// makes git refuse a non-empty dir. The dir itself is kept since it may be a
/// mount point (e.g. a PVC).
async fn clean_workspace_dir(dir: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let ft = match entry.file_type().await {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        let result = if ft.is_dir() {
            tokio::fs::remove_dir_all(&path).await
        } else {
            tokio::fs::remove_file(&path).await
        };
        if let Err(e) = result {
            warn!(path = %path.display(), error = %e, "Failed to clean workspace entry");
        }
    }
    info!(dir = %dir, "Cleaned workspace directory for next clone attempt");
}

/// Inject a token into an HTTPS clone URL: `https://host/path` becomes
/// `https://x-access-token:{token}@host/path`, replacing any embedded
/// credentials.
pub(crate) fn inject_token_into_url(url: &str, token: &str) -> String {
    if let Some(rest) = url.strip_prefix("https://") {
        // Strip any existing credentials (user:pass@)
        let host_and_path = if let Some(at_pos) = rest.find('@') {
            &rest[at_pos + 1..]
        } else {
            rest
        };
        format!("https://x-access-token:{token}@{host_and_path}")
    } else {
        url.to_string()
    }
}

/// Resolve git user name and email from the GitHub API.
async fn resolve_github_user() -> Result<(Option<String>, Option<String>), String> {
    let output = Command::new("gh")
        .args(["api", "user"])
        .output()
        .await
        .map_err(|e| format!("Failed to run gh api user: {e}"))?;

    if !output.status.success() {
        return Err("gh api user failed".to_string());
    }

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| format!("Failed to parse: {e}"))?;

    let name = json
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| json.get("login").and_then(|v| v.as_str()))
        .map(String::from);

    let email = json
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            json.get("login")
                .and_then(|v| v.as_str())
                .map(|login| format!("{login}@users.noreply.github.com"))
        });

    Ok((name, email))
}

/// Sets the broker-backed credential helper as `origin`'s only one, via
/// `--replace-all`.
async fn wire_broker_git_helper(origin: &str) {
    if !std::path::Path::new(BROKER_HELPER_PATH).exists() {
        info!(
            path = BROKER_HELPER_PATH,
            "Broker credential helper script not present — git has no credential helper"
        );
        return;
    }

    let helper_value = format!("!{BROKER_HELPER_PATH}");
    let key = format!("credential.{origin}.helper");
    if let Err(e) = run_git(
        &mut git_command::plain().into(),
        &["config", "--global", "--replace-all", &key, &helper_value],
    )
    .await
    {
        warn!(error = %e, origin, "Failed to wire moatless-git-cred — git has no credential helper");
        return;
    }

    info!(
        helper = BROKER_HELPER_PATH,
        origin, "Wired broker-backed git credential helper"
    );
}

/// The variable [`CLONE_TOKEN_HELPER`] reads the clone token from.
const CLONE_TOKEN_ENV: &str = "MOATLESS_CLONE_TOKEN";

/// A helper answering with the token in [`CLONE_TOKEN_ENV`]. `-c` puts it after
/// the configured helpers, so it answers only when the broker does not, and
/// nothing writes it into the checkout's config.
///
/// Set for [`CloneToken::origin`] alone: [`finish_checkout`] fetches from the
/// remote a restored `.git/config` names, which may be any host.
const CLONE_TOKEN_HELPER: &str = "helper=!f() { test \"$1\" = get || exit 0; \
     echo username=x-access-token; echo \"password=$MOATLESS_CLONE_TOKEN\"; }; f";

/// Run `command <git_args>`, offering `token` to git only for this process, and
/// failing once an HTTP transfer moves under 1 KiB/s for `stall_secs`.
async fn run_clone(
    mut command: Command,
    git_args: &[&str],
    token: Option<&CloneToken>,
    stall_secs: u64,
) -> Result<(), String> {
    command
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1000")
        .env("GIT_HTTP_LOW_SPEED_TIME", stall_secs.to_string());
    if let Some(token) = token {
        command
            .args([
                "-c",
                &format!("credential.{}.{CLONE_TOKEN_HELPER}", token.origin),
            ])
            .env(CLONE_TOKEN_ENV, &token.secret);
    }
    let output = command
        .args(git_args)
        .output()
        .await
        .map_err(|e| format!("Failed to run git: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(())
}

/// A `git` for the checkout at `dest`; see [`git_command`].
async fn checkout_git(dest: &str) -> Result<Command, String> {
    git_command::for_checkout(dest)
        .await
        .map_err(|e| e.to_string())
}

/// Run `git` with `args` and return an error if it fails.
async fn run_git(git: &mut Command, args: &[&str]) -> Result<(), String> {
    let output = git
        .args(args)
        .output()
        .await
        .map_err(|e| format!("Failed to run git: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git failed: {stderr}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests;
