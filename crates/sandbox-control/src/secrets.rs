//! Task credential resolution for sandbox runtime consumers.

use moatless_types::workspace::WorkspaceId;
use std::collections::HashMap;
use std::sync::Arc;

pub use moatless_core::secret_keys::is_model_credential_key;
use moatless_core::secret_keys::{
    ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, ANTHROPIC_BASE_URL, CLAUDE_CODE_OAUTH_TOKEN,
    CODEX_AUTH_JSON, GITHUB_TOKEN, GITLAB_TOKEN, OPENAI_API_KEY, OPENAI_BASE_URL,
    is_proxied_credential_key,
};
use tracing::warn;

use crate::commit_author::{fill_co_author, fill_commit_author};
use moatless_core::secret_keys::{is_process_control_key, is_reserved_key, is_sandbox_floor_key};
use moatless_types::access_control::Actor;
use moatless_types::attribution::Attribution;
use moatless_types::credential_key::{GH_TOKEN, GIT_CO_AUTHOR, GIT_TOKEN};
use moatless_workspace_types::repository::SourceControlProviderKind as GitHostProvider;
use moatless_workspace_types::repository::SourceControlRepo;

use crate::lifecycle::ingress::{SandboxIdentity, SandboxIngress};
use moatless_ports::identity::{
    CommitIdentity, GitHostTokenError, GitHostTokenIssuer, HarnessCredentials, SecretResolver,
};
use moatless_ports::source_control::ProviderCredentials;
use moatless_workspace_ports::WorkspaceResolver;
use moatless_workspace_types::repository::Repository;

pub const GIT_USER_NAME: &str = "GIT_USER_NAME";
pub const GIT_USER_EMAIL: &str = "GIT_USER_EMAIL";

/// A repository and its driver's `credentials` facet.
#[derive(Clone, Copy)]
pub struct PrimaryRepository<'a> {
    pub repo: &'a SourceControlRepo,
    pub credentials: &'a dyn ProviderCredentials,
}

pub struct TaskCredentialInputs<'a> {
    pub task_id: &'a str,
    /// The identity the task acts as, and the Workspace it acts on behalf of.
    /// Taken whole (not just a user id) so the git-host token resolved here
    /// matches what every other caller resolves for this task.
    pub actor: &'a Actor,
    /// Who the Task's commits credit as co-author: the first person
    /// [`Attribution::credited`] names that is not the commit's own author.
    pub attribution: &'a Attribution,
    /// The Workspace's primary repository, whose App or instance bot authors
    /// the commits; see [`fill_commit_author`](crate::commit_author).
    pub primary_repository: Option<PrimaryRepository<'a>>,
    /// The one way to a git-host token. Supplied once at the composition root,
    /// so this struct threads no credential ports of its own.
    pub git_host_tokens: Option<&'a Arc<dyn GitHostTokenIssuer>>,
    /// The actor's git author identity — the source of `GIT_USER_NAME` /
    /// `GIT_USER_EMAIL`. Bots get both; human users get their account email
    /// when set (name still resolves via the GitHub API).
    pub users: Option<&'a Arc<dyn CommitIdentity>>,
    /// The Workspace's own `env_vars` — plain configuration rather than
    /// credentials — resolved with [`resolve_workspace_env_vars`].
    ///
    pub workspace_env_vars: HashMap<String, String>,
    /// `GITLAB_TOKEN_TO_PODS`: whether a GitLab token still reaches the pod,
    /// for an image built before GitLab cloned through the backend git proxy.
    /// When false, `GITLAB_TOKEN` and `GIT_TOKEN` are withheld whatever their
    /// source.
    pub gitlab_token_to_pods: bool,
    /// The Task's own agent environment, which outranks a Workspace env var
    /// of the same name.
    pub agent_env: Vec<(&'static str, &'static str)>,
    /// The placeholder for each route secret of the pod's zone, by key. Each
    /// replaces any other value of its key.
    pub network_placeholders: HashMap<String, String>,
}

/// Resolve what a task's sandbox gets in its environment.
///
/// Deliberately no user or global secret: `moat secret run` reads one by name
/// for one command, so a secret stored in one Task never acts on another.
///
/// No GitHub, Forgejo or model credential is ever returned, whatever its
/// source: the pod reaches each through a backend proxy or the model gateway,
/// which holds the credential instead of handing it to the pod.
pub async fn resolve_task_credentials(
    mut input: TaskCredentialInputs<'_>,
) -> HashMap<String, String> {
    let mut credentials: HashMap<String, String> = HashMap::new();
    for (key, value) in std::mem::take(&mut input.workspace_env_vars) {
        // Guarded here too: `fill_git_host_tokens` below fills only an empty
        // slot, so a git-host key arriving here would suppress the validated
        // resolver, not just outrank it.
        if is_platform_owned_key(&key) {
            continue;
        }
        credentials.entry(key).or_insert(value);
    }

    if input.gitlab_token_to_pods {
        fill_git_host_tokens(&mut credentials, input.git_host_tokens, input.actor).await;
    }

    let author = fill_commit_author(&mut credentials, &input).await;
    fill_co_author(&mut credentials, &input, author).await;

    for (name, value) in std::mem::take(&mut input.agent_env) {
        credentials.insert(name.to_string(), value.to_string());
    }
    // Deliberately over every other source: a value left under a route
    // secret's key reaches the gateway as a caller's own credential, past the
    // route's rules.
    for (key, placeholder) in std::mem::take(&mut input.network_placeholders) {
        if credentials.insert(key.clone(), placeholder).is_some() {
            tracing::warn!(
                key = %key,
                task_id = input.task_id,
                "Dropped a value set under a route secret's key for its placeholder"
            );
        }
    }
    // Screened last rather than per source: a Workspace may set any of these
    // names, and none of them may leave the backend.
    credentials.retain(|key, _| {
        !is_proxied_credential_key(key)
            && (input.gitlab_token_to_pods || !matches!(key.as_str(), GITLAB_TOKEN | GIT_TOKEN))
    });
    credentials
}

/// The Anthropic keys the model gateway calls upstream with for `actor`.
///
/// Precedence: Workspace `env_vars`, then the connected Claude account, then
/// stored secrets.
pub async fn resolve_task_anthropic_credentials(
    actor: &Actor,
    secrets: Option<&Arc<dyn SecretResolver>>,
    provider_tokens: Option<&Arc<dyn HarnessCredentials>>,
    workspace_env_vars: HashMap<String, String>,
) -> HashMap<String, String> {
    let mut credentials = HashMap::new();
    for (key, value) in workspace_env_vars {
        if !is_platform_owned_key(&key) {
            credentials.entry(key).or_insert(value);
        }
    }
    let user_id = actor.user_id();
    if let Some(provider_tokens) = provider_tokens {
        fill_claude_token(&mut credentials, provider_tokens, user_id).await;
    }
    fill_from_stored(&mut credentials, secrets, user_id).await;
    credentials.retain(|key, _| {
        matches!(
            key.as_str(),
            ANTHROPIC_API_KEY | ANTHROPIC_AUTH_TOKEN | ANTHROPIC_BASE_URL | CLAUDE_CODE_OAUTH_TOKEN
        )
    });
    credentials
}

/// The OpenAI keys the model gateway's Codex upstream is called with for
/// `actor`, with the precedence of [`resolve_task_anthropic_credentials`]. The
/// actor's Codex login is not among them: the gateway adds it.
pub async fn resolve_task_openai_credentials(
    actor: &Actor,
    secrets: Option<&Arc<dyn SecretResolver>>,
    provider_tokens: Option<&Arc<dyn HarnessCredentials>>,
    workspace_env_vars: HashMap<String, String>,
) -> HashMap<String, String> {
    let mut credentials = HashMap::new();
    for (key, value) in workspace_env_vars {
        if !is_platform_owned_key(&key) {
            credentials.entry(key).or_insert(value);
        }
    }
    let user_id = actor.user_id();
    if let Some(provider_tokens) = provider_tokens {
        fill_openai_key(&mut credentials, provider_tokens, user_id).await;
    }
    fill_from_stored(&mut credentials, secrets, user_id).await;
    credentials.retain(|key, _| {
        matches!(
            key.as_str(),
            OPENAI_API_KEY | OPENAI_BASE_URL | CODEX_AUTH_JSON
        )
    });
    credentials
}

/// Refuses a route secret under a name no sandbox may hold, whose placeholder
/// would never reach the pod.
pub fn check_route_secret_keys(
    profiles: &moatless_core::sandbox_profiles::SandboxProfiles,
) -> Result<(), String> {
    profiles.check_route_secret_keys(is_withheld_from_sandbox)
}

/// Whether a secret named `key` is one no sandbox may hold: the platform owns
/// it, a backend proxy presents it, or it controls how a process starts.
pub fn is_withheld_from_sandbox(key: &str) -> bool {
    is_platform_owned_key(key) || is_proxied_credential_key(key) || is_process_control_key(key)
}

/// The GitHub token a task's run-as identity presents through the backend's
/// GitHub proxy. The preflight resolves here too, so a task it admits is one
/// the proxy serves.
///
/// arch-allow(provider-kind-branch): only the GitHub proxy hands a pod this token.
pub async fn resolve_task_github_token(
    git_host_tokens: Option<&Arc<dyn GitHostTokenIssuer>>,
    actor: &Actor,
    repository: Option<&Repository>,
) -> Option<Result<String, GitHostTokenError>> {
    let repo = task_git_host_repo(repository)?;
    if repo.provider() != GitHostProvider::Github {
        return None;
    }
    Some(
        git_host_tokens?
            .token(actor, &repo.credential_account())
            .await,
    )
}

/// Resolve the token a task's identity presents for `repository`, whatever
/// provider hosts it; `None` when the repository names no parseable remote.
///
/// Unlike [`resolve_task_github_token`], answers for every provider: callers
/// prove a credential resolves and never hand one to a pod.
///
/// The preflight and the git proxy both resolve here, so they cannot disagree.
pub async fn resolve_task_git_token(
    git_host_tokens: Option<&Arc<dyn GitHostTokenIssuer>>,
    actor: &Actor,
    repository: Option<&Repository>,
) -> Option<Result<String, GitHostTokenError>> {
    let repo = task_git_host_repo(repository)?;
    Some(
        git_host_tokens?
            .token(actor, &repo.credential_account())
            .await,
    )
}

/// The Workspace a task's credentials are resolved against, and the run-as
/// identity its Sandbox pins.
#[derive(Default)]
pub struct TaskCredentialTargets {
    pub workspace_id: Option<String>,
    /// The identities [`resolve_task_actor`] takes off the Sandbox row.
    pub identity: SandboxIdentity,
}

/// Resolve the Workspace and run-as identity a task's sandbox draws
/// credentials against, both off the task's Sandbox row.
pub async fn resolve_task_credential_targets(
    sandboxes: Option<&Arc<SandboxIngress>>,
    task_id: &str,
) -> TaskCredentialTargets {
    let Some(sandboxes) = sandboxes else {
        return TaskCredentialTargets::default();
    };
    let Ok(Some(intent)) = sandboxes.intent(task_id).await else {
        return TaskCredentialTargets::default();
    };
    let identity = match sandboxes.identity(intent.sandbox_id.as_str()).await {
        Ok(identity) => identity.unwrap_or_default(),
        Err(e) => {
            warn!(task_id, error = %e, "Failed to read the sandbox run-as identity");
            SandboxIdentity::default()
        }
    };
    TaskCredentialTargets {
        workspace_id: Some(intent.workspace_id),
        identity,
    }
}

/// Resolve the Workspace's own `env_vars` — configuration, not credentials.
///
/// Platform-owned keys are dropped; an unreadable Workspace yields no vars,
/// narrowing access rather than widening it.
pub async fn resolve_workspace_env_vars(
    workspaces: Option<&Arc<dyn WorkspaceResolver>>,
    workspace_id: Option<&str>,
) -> HashMap<String, String> {
    let (Some(workspaces), Some(workspace_id)) = (workspaces, workspace_id) else {
        return HashMap::new();
    };
    let resolved = match workspaces.resolve(&WorkspaceId::new(workspace_id)).await {
        Ok(workspace) => workspace.and_then(|workspace| workspace.env_vars),
        Err(e) => {
            warn!(error = %e, workspace_id, "Failed to read the workspace env vars");
            None
        }
    };
    let mut env_vars = resolved.unwrap_or_default();
    env_vars.retain(|key, _| !is_platform_owned_key(key));
    env_vars
}

/// Keys a Workspace's `env_vars` must never define on any channel reaching a
/// pod.
///
/// Reserved runtime keys, the sandbox's Claude Code floor
/// ([`is_sandbox_floor_key`]), every git-auth key ([`is_git_auth_key`]) and
/// [`GIT_CO_AUTHOR`], which only the backend may set.
pub fn is_platform_owned_key(key: &str) -> bool {
    is_reserved_key(key)
        || is_sandbox_floor_key(key)
        || is_git_auth_key(key)
        || key == GIT_CO_AUTHOR
}

/// Every git-authentication key minted for a task's run-as identity.
///
/// A Workspace value under one would win: [`fill_git_host_tokens`] fills only
/// unset keys, `credentials::fetch` keeps a Workspace `GIT_TOKEN` when no
/// provider token resolves, and a `GH_TOKEN` in a pod's env would hand the
/// agent a GitHub token no resolver validated.
pub fn is_git_auth_key(key: &str) -> bool {
    matches!(key, GITHUB_TOKEN | GITLAB_TOKEN | GH_TOKEN | GIT_TOKEN)
}

/// The identity a Task's sandbox acts as on a git host: `task_run_as` when set,
/// else the Workspace's `run_as_user_id`, else `person`.
///
/// `person` is [`SandboxIdentity::acting_user_id`], carried as any other
/// identity's [`Actor::person`]. An unreadable Workspace degrades to `person`;
/// a driver with no git-host connection resolves no token, never the owner's.
pub async fn resolve_task_actor(
    workspaces: Option<&Arc<dyn WorkspaceResolver>>,
    workspace_id: Option<&str>,
    task_run_as: Option<&str>,
    person: &str,
) -> Actor {
    run_as_identity(workspaces, workspace_id, task_run_as, person)
        .await
        .on_behalf_of(Some(person))
}

async fn run_as_identity(
    workspaces: Option<&Arc<dyn WorkspaceResolver>>,
    workspace_id: Option<&str>,
    task_run_as: Option<&str>,
    person: &str,
) -> Actor {
    let owner = Actor::of(person);
    // A Task naming its own run-as answers the question outright; the Workspace
    // is consulted only when it does not. `Actor::run_as` folds the owner
    // fallback in, so it is never `None` here and cannot be the branch's guard.
    if let Some(task_run_as) = task_run_as.filter(|id| !id.is_empty()) {
        return Actor::of(task_run_as);
    }
    let (Some(workspaces), Some(workspace_id)) = (workspaces, workspace_id) else {
        return owner;
    };
    let run_as = match workspaces.resolve(&WorkspaceId::new(workspace_id)).await {
        Ok(workspace) => workspace.and_then(|workspace| workspace.run_as_user_id),
        Err(e) => {
            warn!(error = %e, workspace_id, "Failed to read the workspace run-as identity");
            None
        }
    };
    Actor::run_as(run_as.as_deref(), Some(owner.clone())).unwrap_or(owner)
}

/// Fills the keys `credentials` lacks from the stored secrets of `user_id`.
async fn fill_from_stored(
    credentials: &mut HashMap<String, String>,
    secrets: Option<&Arc<dyn SecretResolver>>,
    user_id: &str,
) {
    let Some(secrets) = secrets else {
        return;
    };
    match secrets.plaintext(user_id).await {
        Ok(stored) => {
            for (key, value) in stored {
                credentials.entry(key).or_insert(value);
            }
        }
        Err(e) => warn!(user_id, error = %e, "Failed to resolve stored secrets"),
    }
}

/// The repository a task's git-host token is minted against.
fn task_git_host_repo(repository: Option<&Repository>) -> Option<&SourceControlRepo> {
    let repository = repository?;
    repository.remote.as_ref()?.host_repo.as_ref()
}

/// Resolve the git-host tokens this task's sandbox needs, from the actor's own
/// rows or its Workspace's pin.
///
/// Only `GITLAB_TOKEN`, filled whenever held since a workspace may mount
/// several hosts' repos. GitHub is answered by the backend's proxies.
async fn fill_git_host_tokens(
    credentials: &mut HashMap<String, String>,
    git_host_tokens: Option<&Arc<dyn GitHostTokenIssuer>>,
    actor: &Actor,
) {
    let Some(git_host_tokens) = git_host_tokens else {
        return;
    };

    if !credentials.contains_key(GITLAB_TOKEN) {
        insert_token(
            credentials,
            GITLAB_TOKEN,
            actor,
            git_host_tokens
                .token(
                    actor,
                    &moatless_types::source_control::SourceControlAccount::Gitlab,
                )
                .await,
        );
    }
}

/// Store a resolved token, or account for why there is none.
///
/// Not-connected is silent (preflight turns that into a refusal); any other
/// failure is a broken credential an operator needs to see.
fn insert_token(
    credentials: &mut HashMap<String, String>,
    key: &str,
    actor: &Actor,
    resolved: Result<String, GitHostTokenError>,
) {
    match resolved {
        Ok(token) => {
            credentials.insert(key.to_string(), token);
        }
        Err(GitHostTokenError::NoCredential { .. }) => {}
        Err(e) => {
            warn!(error = %e, actor = %actor, key, "Failed to resolve a git-host token for the sandbox");
        }
    }
}

/// Fill `OPENAI_API_KEY` from the user's stored OpenAI key, unless one already
/// resolved.
async fn fill_openai_key(
    credentials: &mut HashMap<String, String>,
    provider_tokens: &Arc<dyn HarnessCredentials>,
    user_id: &str,
) {
    if credentials.contains_key(OPENAI_API_KEY) {
        return;
    }
    match provider_tokens.provider_token(user_id, "openai").await {
        Ok(Some(token)) => {
            credentials.insert(OPENAI_API_KEY.to_string(), token);
        }
        Ok(None) => {}
        Err(e) => {
            warn!(error = %e, user_id, "Failed to query openai provider_token");
        }
    }
}

/// Fill `CLAUDE_CODE_OAUTH_TOKEN` from the user's connected Claude account,
/// unless a Claude credential already resolved.
async fn fill_claude_token(
    credentials: &mut HashMap<String, String>,
    provider_tokens: &Arc<dyn HarnessCredentials>,
    user_id: &str,
) {
    if credentials.contains_key(CLAUDE_CODE_OAUTH_TOKEN)
        || credentials.contains_key(ANTHROPIC_API_KEY)
    {
        return;
    }
    match provider_tokens.provider_token(user_id, "claude").await {
        Ok(Some(token)) => {
            credentials.insert(CLAUDE_CODE_OAUTH_TOKEN.to_string(), token);
        }
        Ok(None) => {}
        Err(e) => {
            warn!(error = %e, user_id, "Failed to query claude provider_token");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- preflight trust: what the sandbox receives for GITHUB_TOKEN ---
    //
    // Which stored row or secret an identity's token comes from is the
    // issuer's question, asserted where the issuer lives. What is asserted
    // here is the flattening around it: a failure leaves the slot empty.

    use moatless_ports::identity::{
        MockGitHostTokenIssuer, MockHarnessCredentials, MockSecretResolver,
    };

    fn github_repository(scope: moatless_types::access_control::Scope) -> Repository {
        Repository {
            id: "repo-1".to_string(),
            name: "repo".to_string(),
            kind: moatless_workspace_types::repository::RepositoryKind::Remote,
            remote: Some(moatless_workspace_types::repository::RepositoryRemote {
                url: "https://github.com/acme/repo.git".to_string(),
                host_repo: Some(
                    moatless_workspace_types::repository::SourceControlRepo::new(
                        moatless_workspace_types::repository::SourceControlProviderKind::Github,
                        "github.com",
                        "acme",
                        "repo",
                    ),
                ),
            }),
            default_branch: None,
            description: None,
            provider: Some(moatless_workspace_types::repository::SourceControlProviderKind::Github),
            scope,
            owner_user_id: Some("u1".to_string()),
            created_by: Some("u1".to_string()),
            deleted: false,
            created_at: None,
            updated_at: None,
        }
    }

    fn no_credential(actor: &Actor, provider: GitHostProvider) -> GitHostTokenError {
        GitHostTokenError::NoCredential {
            actor: actor.clone(),
            provider,
            host: None,
        }
    }

    /// An issuer that answers every host with `token`, or holds nothing.
    fn issuer(token: Option<&'static str>) -> Arc<dyn GitHostTokenIssuer> {
        let mut issuer = MockGitHostTokenIssuer::new();
        issuer.expect_token().returning(move |actor, repo| {
            token
                .map(str::to_string)
                .ok_or_else(|| no_credential(actor, repo.provider()))
        });
        Arc::new(issuer)
    }

    fn secrets_holding(entries: &[(&str, &str)]) -> Arc<dyn SecretResolver> {
        let resolved: HashMap<String, String> = entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let mut secrets = MockSecretResolver::new();
        secrets
            .expect_plaintext()
            .returning(move |_| Ok(resolved.clone()));
        Arc::new(secrets)
    }

    const NO_ATTRIBUTION: Attribution = Attribution {
        driver: None,
        reporter: None,
        owner: None,
    };

    /// Inputs for the whole-chain test.
    fn workspace_github_inputs<'a>(
        actor: &'a Actor,
        git_host_tokens: &'a Arc<dyn GitHostTokenIssuer>,
    ) -> TaskCredentialInputs<'a> {
        TaskCredentialInputs {
            task_id: "t1",
            actor,
            attribution: &NO_ATTRIBUTION,
            primary_repository: None,
            git_host_tokens: Some(git_host_tokens),
            users: None,
            workspace_env_vars: HashMap::new(),
            gitlab_token_to_pods: true,
            agent_env: Vec::new(),
            network_placeholders: HashMap::new(),
        }
    }

    // --- the workspace names the identity every task on it acts as ---

    fn workspace_running_as(run_as_user_id: Option<&str>) -> Arc<dyn WorkspaceResolver> {
        workspace_resolving_to(run_as_user_id, None)
    }

    /// A resolver whose single Workspace carries the given run-as identity and
    /// `env_vars`.
    fn workspace_resolving_to(
        run_as_user_id: Option<&str>,
        env_vars: Option<HashMap<String, String>>,
    ) -> Arc<dyn WorkspaceResolver> {
        let run_as = run_as_user_id.map(str::to_string);
        let mut resolver = moatless_workspace_ports::MockWorkspaceResolver::new();
        resolver.expect_resolve().returning(move |id| {
            Ok(Some(moatless_workspace_ports::ResolvedWorkspace {
                id: id.clone(),
                name: "ws".to_string(),
                docker_image: None,
                docker_access: None,
                system_prompt: None,
                setup_commands: None,
                env_vars: env_vars.clone(),
                resources: None,
                language_servers: None,
                profile: None,
                node_selector: None,
                run_as_user_id: run_as.clone(),
                deleted: false,
            }))
        });
        Arc::new(resolver)
    }

    // --- what a workspace may configure ---

    #[tokio::test]
    async fn a_workspace_cannot_redefine_a_reserved_runtime_key() {
        let workspaces = workspace_resolving_to(
            None,
            Some(HashMap::from([
                ("TASK_ID".to_string(), "hijacked".to_string()),
                ("USER_AUTH_TOKEN".to_string(), "hijacked".to_string()),
                ("CARGO_BUILD_JOBS".to_string(), "4".to_string()),
            ])),
        );

        let env_vars = resolve_workspace_env_vars(Some(&workspaces), Some("ws_1")).await;

        assert_eq!(
            env_vars,
            HashMap::from([("CARGO_BUILD_JOBS".to_string(), "4".to_string())])
        );
    }

    /// `fill_git_host_tokens` fills only a slot that is still empty, so a
    /// workspace-declared git-host token would suppress the validated resolver
    /// outright, not merely outrank it.
    #[tokio::test]
    async fn a_workspace_cannot_declare_a_git_host_token_as_plain_config() {
        let workspaces = workspace_resolving_to(
            None,
            Some(HashMap::from([
                (GITHUB_TOKEN.to_string(), "ghp_bypass".to_string()),
                (GITLAB_TOKEN.to_string(), "glpat_bypass".to_string()),
                // The two the pod derives rather than resolves: GH_TOKEN would
                // reach the agent's env, and init::git clones with GIT_TOKEN
                // whenever no provider token overwrote it.
                (GH_TOKEN.to_string(), "ghp_bypass".to_string()),
                (GIT_TOKEN.to_string(), "ghp_bypass".to_string()),
                ("CARGO_BUILD_JOBS".to_string(), "4".to_string()),
            ])),
        );

        let env_vars = resolve_workspace_env_vars(Some(&workspaces), Some("ws_1")).await;

        assert_eq!(
            env_vars,
            HashMap::from([("CARGO_BUILD_JOBS".to_string(), "4".to_string())])
        );
    }

    /// The merge refuses one too, so a caller assembling `workspace_env_vars`
    /// from somewhere other than the resolver cannot reopen the bypass.
    ///
    /// The user here holds a real row: without the guard the workspace value
    /// would occupy the slot before it is ever consulted.
    #[tokio::test]
    async fn a_workspace_env_git_host_token_never_suppresses_the_resolver() {
        let actor = Actor::of("u1");
        let git_host_tokens = issuer(Some("glpat_validated"));

        let mut inputs = workspace_github_inputs(&actor, &git_host_tokens);
        inputs.workspace_env_vars = HashMap::from([
            (GITLAB_TOKEN.to_string(), "glpat_bypass".to_string()),
            (GH_TOKEN.to_string(), "ghp_bypass".to_string()),
            (GIT_TOKEN.to_string(), "ghp_bypass".to_string()),
        ]);

        let credentials = resolve_task_credentials(inputs).await;

        assert_eq!(credentials[GITLAB_TOKEN], "glpat_validated");
        assert!(!credentials.contains_key(GH_TOKEN));
        assert!(!credentials.contains_key(GIT_TOKEN));
    }

    #[tokio::test]
    async fn without_gitlab_token_to_pods_no_gitlab_token_reaches_the_pod() {
        let actor = Actor::of("u1");
        let git_host_tokens = issuer(Some("glpat_validated"));
        let mut inputs = workspace_github_inputs(&actor, &git_host_tokens);
        inputs.gitlab_token_to_pods = false;

        let credentials = resolve_task_credentials(inputs).await;

        assert!(!credentials.contains_key(GITLAB_TOKEN), "{credentials:?}");
        assert!(!credentials.contains_key(GIT_TOKEN), "{credentials:?}");
    }

    #[tokio::test]
    async fn no_workspace_yields_no_env_vars() {
        assert!(
            resolve_workspace_env_vars(None, Some("ws_1"))
                .await
                .is_empty()
        );
        let workspaces = workspace_resolving_to(None, None);
        assert!(
            resolve_workspace_env_vars(Some(&workspaces), None)
                .await
                .is_empty()
        );
        assert!(
            resolve_workspace_env_vars(Some(&workspaces), Some("ws_1"))
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_workspace_run_as_identity_beats_whoever_started_the_task() {
        // The point of the feature: the workspace names the account, not
        // whoever happened to start the task.
        let workspaces = workspace_running_as(Some("bot"));
        let actor = resolve_task_actor(Some(&workspaces), Some("ws_1"), None, "starter").await;
        assert_eq!(actor.user_id(), "bot");
    }

    #[tokio::test]
    async fn a_run_as_identity_carries_the_owner_whose_access_caps_it() {
        let workspaces = workspace_running_as(Some("bot"));
        let actor = resolve_task_actor(Some(&workspaces), Some("ws_1"), None, "starter").await;
        assert_eq!(actor.person(), Some("starter"));

        let actor =
            resolve_task_actor(Some(&workspaces), Some("ws_1"), Some("reviewer"), "starter").await;
        assert_eq!(actor.person(), Some("starter"));

        let workspaces = workspace_running_as(None);
        let actor = resolve_task_actor(Some(&workspaces), Some("ws_1"), None, "starter").await;
        assert_eq!(
            actor.person(),
            None,
            "the owner acting as itself is uncapped"
        );
    }

    #[tokio::test]
    async fn a_task_run_as_identity_beats_the_workspace_account() {
        // `moat tasks create --run-as` is one admin naming one bot for one
        // task; a Workspace account applies to everything that runs in it, so
        // the narrower statement wins.
        let workspaces = workspace_running_as(Some("bot"));
        let actor =
            resolve_task_actor(Some(&workspaces), Some("ws_1"), Some("reviewer"), "starter").await;
        assert_eq!(actor.user_id(), "reviewer");
    }

    #[tokio::test]
    async fn a_workspace_naming_nobody_leaves_the_task_owner_acting() {
        let workspaces = workspace_running_as(None);
        let actor = resolve_task_actor(Some(&workspaces), Some("ws_1"), None, "starter").await;
        assert_eq!(actor.user_id(), "starter");
    }

    #[tokio::test]
    async fn a_task_with_no_workspace_acts_as_its_own_owner() {
        let workspaces = workspace_running_as(Some("bot"));
        assert_eq!(
            resolve_task_actor(Some(&workspaces), None, None, "starter")
                .await
                .user_id(),
            "starter"
        );
        assert_eq!(
            resolve_task_actor(None, Some("ws_1"), None, "starter")
                .await
                .user_id(),
            "starter"
        );
    }

    /// The pod reaches GitHub only through the backend's proxies, so no
    /// GitHub token reaches it on any channel, even one the issuer would mint.
    #[tokio::test]
    async fn no_github_credential_reaches_a_pod_whatever_its_source() {
        let actor = Actor::of("u1");
        let issuer = issuer(Some("gho_from_user"));
        let mut inputs = workspace_github_inputs(&actor, &issuer);
        inputs.workspace_env_vars = HashMap::from([
            (GITHUB_TOKEN.to_string(), "ghp_workspace".to_string()),
            (GH_TOKEN.to_string(), "ghp_workspace".to_string()),
        ]);

        let credentials = resolve_task_credentials(inputs).await;

        assert!(!credentials.contains_key(GITHUB_TOKEN));
        assert!(!credentials.contains_key(GH_TOKEN));
        assert_eq!(
            credentials[GITLAB_TOKEN], "gho_from_user",
            "GitLab is still delivered"
        );
    }

    /// A route secret reaches the pod as its placeholder, whatever else names
    /// its key: a Workspace env var or the agent env.
    #[tokio::test]
    async fn a_route_secret_reaches_the_pod_as_its_placeholder_over_any_value_of_its_key() {
        let actor = Actor::of("u1");
        let issuer = issuer(None);
        let mut inputs = workspace_github_inputs(&actor, &issuer);
        inputs.workspace_env_vars = HashMap::from([
            ("ENV_KEY".to_string(), "env".to_string()),
            ("OTHER_ENV".to_string(), "other".to_string()),
        ]);
        inputs.agent_env = vec![("AGENT_KEY", "agent")];
        inputs.network_placeholders = HashMap::from([
            ("ENV_KEY".to_string(), "msk_ENV_KEY_0123".to_string()),
            ("AGENT_KEY".to_string(), "msk_AGENT_KEY_0123".to_string()),
            (
                "LINEAR_API_KEY".to_string(),
                "msk_LINEAR_API_KEY_0123".to_string(),
            ),
        ]);

        let credentials = resolve_task_credentials(inputs).await;

        assert_eq!(credentials["ENV_KEY"], "msk_ENV_KEY_0123");
        assert_eq!(credentials["AGENT_KEY"], "msk_AGENT_KEY_0123");
        assert_eq!(credentials["LINEAR_API_KEY"], "msk_LINEAR_API_KEY_0123");
        assert_eq!(credentials["OTHER_ENV"], "other");
    }

    #[tokio::test]
    async fn the_agent_env_outranks_a_workspace_env_var() {
        let actor = Actor::of("u1");
        let issuer = issuer(None);
        let mut inputs = workspace_github_inputs(&actor, &issuer);
        inputs.workspace_env_vars =
            HashMap::from([("CLAUDE_CODE_PROMPT_CACHE_TTL".to_string(), "5m".to_string())]);
        inputs.agent_env = vec![("CLAUDE_CODE_PROMPT_CACHE_TTL", "1h")];

        let credentials = resolve_task_credentials(inputs).await;

        assert_eq!(credentials["CLAUDE_CODE_PROMPT_CACHE_TTL"], "1h");
    }

    #[tokio::test]
    async fn an_identity_with_no_git_host_credential_gets_an_empty_slot() {
        // `fill_git_host_tokens` flattens every failure the issuer reports: the
        // sandbox starts without the variable rather than with somebody else's
        // token. Preflight is where the absence becomes a refusal.
        let repository = github_repository(moatless_types::access_control::Scope::User);
        let token =
            resolve_task_github_token(Some(&issuer(None)), &Actor::of("u1"), Some(&repository))
                .await
                .and_then(Result::ok);
        assert_eq!(token, None);
    }

    /// Forgejo is proxied, so the pod never holds the credential.
    #[tokio::test]
    async fn no_forgejo_credential_reaches_a_pod_whatever_its_source() {
        use moatless_core::secret_keys::forgejo_oauth_stash_key;

        let stash = forgejo_oauth_stash_key("git.acme.dev");
        let actor = Actor::of("u1");
        let issuer = issuer(None);

        let mut inputs = workspace_github_inputs(&actor, &issuer);
        inputs.workspace_env_vars = HashMap::from([
            (
                moatless_core::secret_keys::forgejo_token_key("git.acme.dev"),
                "pat".to_string(),
            ),
            (stash, "oauth-stash".to_string()),
            ("GRAFANA_URL".to_string(), "https://g".to_string()),
        ]);

        let credentials = resolve_task_credentials(inputs).await;

        assert_eq!(
            credentials,
            HashMap::from([("GRAFANA_URL".to_string(), "https://g".to_string())])
        );
    }

    /// Every model is reached through the backend's gateway, so no model key
    /// or base URL a Workspace sets reaches a pod.
    #[tokio::test]
    async fn no_model_credential_reaches_a_pod_whatever_its_source() {
        let model_keys = [
            ANTHROPIC_API_KEY,
            ANTHROPIC_AUTH_TOKEN,
            ANTHROPIC_BASE_URL,
            CLAUDE_CODE_OAUTH_TOKEN,
            OPENAI_API_KEY,
            OPENAI_BASE_URL,
            CODEX_AUTH_JSON,
        ];
        let actor = Actor::of("u1");
        let issuer = issuer(None);
        let as_map = |keys: &[&str]| -> HashMap<String, String> {
            keys.iter()
                .map(|key| ((*key).to_string(), "leaked".to_string()))
                .collect()
        };

        let mut inputs = workspace_github_inputs(&actor, &issuer);
        inputs.workspace_env_vars = as_map(&model_keys);

        let credentials = resolve_task_credentials(inputs).await;

        assert!(credentials.is_empty(), "delivered {credentials:?}");
    }

    /// The user's stored OpenAI key, which no pod receives, is what the
    /// gateway presents for them.
    #[tokio::test]
    async fn the_gateway_presents_the_users_stored_openai_key() {
        let mut stored = MockHarnessCredentials::new();
        stored
            .expect_provider_token()
            .withf(|user_id, provider| user_id == "u1" && provider == "openai")
            .returning(|_, _| Ok(Some("sk-stored".to_string())));
        let stored: Arc<dyn HarnessCredentials> = Arc::new(stored);

        let credentials =
            resolve_task_openai_credentials(&Actor::of("u1"), None, Some(&stored), HashMap::new())
                .await;

        assert_eq!(
            credentials.get(OPENAI_API_KEY).map(String::as_str),
            Some("sk-stored")
        );
    }

    /// A connected account's key beats a stale stored one, which still serves
    /// a user who connected none.
    #[tokio::test]
    async fn the_gateway_falls_back_to_a_stored_secret() {
        let stored = secrets_holding(&[(OPENAI_API_KEY, "sk-global"), ("PLAIN", "plain")]);
        for (connected, expected) in [(Some("sk-connected"), "sk-connected"), (None, "sk-global")] {
            let mut accounts = MockHarnessCredentials::new();
            accounts
                .expect_provider_token()
                .returning(move |_, _| Ok(connected.map(str::to_string)));
            let accounts: Arc<dyn HarnessCredentials> = Arc::new(accounts);

            let credentials = resolve_task_openai_credentials(
                &Actor::of("u1"),
                Some(&stored),
                Some(&accounts),
                HashMap::new(),
            )
            .await;

            assert_eq!(
                credentials,
                HashMap::from([(OPENAI_API_KEY.to_string(), expected.to_string())])
            );
        }
    }

    #[test]
    fn only_the_backend_names_a_co_author() {
        assert!(is_platform_owned_key(GIT_CO_AUTHOR));
    }
}
