//! The policy's entry point: the cached scope per Workspace and run-as user,
//! and the log line.

use moatless_types::workspace::WorkspaceId;
use std::sync::Arc;
use std::time::Duration;

use moatless_access::SourceControlCapability;
use moatless_core::proxy_rules::ProxyPolicyMode;
use moatless_core::workspace_sync::GitHubPolicyDefaults;
use moatless_ports::source_control::{
    PolicyScope, PullRequestApiWrite, Refusal, SourceControlPolicy,
};
use moatless_types::source_control::SourceControlRepo;
use moatless_workspace_ports::WorkspaceResolver;
use moka::future::Cache;
use tracing::warn;

use super::{push, scope};
use crate::proxy::grants::EntryReader;

/// Where a request came from and what it asked, for the would-deny line.
pub(crate) struct Request<'a> {
    pub proxy: &'static str,
    pub sandbox_id: &'a str,
    pub workspace_id: &'a str,
    pub method: &'a str,
    pub path: String,
}

/// How long a Workspace's placements and grant are reused, which bounds how
/// late a withdrawn grant takes effect.
const SCOPE_CACHE_TTL: Duration = Duration::from_secs(30);

/// Decides a Workspace's writes through the API and git proxies and the pull
/// request API, holding the scope while each provider's `policy` facet holds
/// its rule table.
pub struct WorkspacePolicy {
    mode: ProxyPolicyMode,
    defaults: GitHubPolicyDefaults,
    workspaces: Arc<dyn WorkspaceResolver>,
    grants: Arc<dyn EntryReader>,
    cache: Cache<String, Arc<PolicyScope>>,
}

impl WorkspacePolicy {
    pub fn new(
        mode: ProxyPolicyMode,
        defaults: GitHubPolicyDefaults,
        workspaces: Arc<dyn WorkspaceResolver>,
        grants: Arc<dyn EntryReader>,
    ) -> Self {
        Self {
            mode,
            defaults,
            workspaces,
            grants,
            cache: Cache::builder()
                .time_to_live(SCOPE_CACHE_TTL)
                .max_capacity(10_000)
                .build(),
        }
    }

    /// The repositories and capabilities `workspace_id` writes with as the
    /// user `run_as`.
    async fn scope(&self, workspace_id: &str, run_as: &str) -> Result<Arc<PolicyScope>, Refusal> {
        let key = format!("{workspace_id}\n{run_as}");
        if let Some(cached) = self.cache.get(&key).await {
            return Ok(cached);
        }
        let unreadable = |e: String| {
            warn!(error = %e, workspace_id, "Failed to read a workspace's source control policy");
            Refusal::new(
                "scope_unreadable",
                "Failed to read this workspace's repositories; retry",
            )
        };
        let placements = self
            .workspaces
            .placements(&WorkspaceId::new(workspace_id))
            .await
            .map_err(|e| unreadable(e.to_string()))?;
        let grant = self
            .grants
            .entry_for(workspace_id)
            .await
            .map_err(unreadable)?;
        let scope = Arc::new(scope::build(
            placements.iter().filter_map(|p| p.repository.as_ref()),
            grant.as_ref().and_then(|g| g.github_policy.as_ref()),
            &self.defaults,
            run_as,
        ));
        self.cache.insert(key, scope.clone()).await;
        Ok(scope)
    }

    /// A REST request's refusal under `rules`, if any. `path` is the
    /// provider's normalised API path; `body` is read only when `rules` asks for it.
    pub(crate) async fn check_rest(
        &self,
        rules: &dyn SourceControlPolicy,
        workspace_id: &str,
        run_as: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(), Refusal> {
        if !Self::is_write(method) {
            return Ok(());
        }
        let scope = self.scope(workspace_id, run_as).await?;
        rules.check_rest(&scope, method, path, body)
    }

    /// Whether `method` writes, and so is checked at all.
    pub(crate) fn is_write(method: &str) -> bool {
        !matches!(method, "GET" | "HEAD" | "OPTIONS")
    }

    /// A GraphQL request's refusal under `rules`, if any.
    pub(crate) async fn check_graphql(
        &self,
        rules: &dyn SourceControlPolicy,
        workspace_id: &str,
        run_as: &str,
        body: &[u8],
    ) -> Result<(), Refusal> {
        if !rules.read_graphql(body)?.writes {
            return rules.check_graphql(None, body);
        }
        let scope = self.scope(workspace_id, run_as).await?;
        rules.check_graphql(Some(&scope), body)
    }

    /// The refusal of a GraphQL write to `repositories`, one per node it names
    /// and `None` for a node whose repository GitHub did not say, which is
    /// refused: the write may reach any repository.
    pub(crate) async fn check_nodes(
        &self,
        workspace_id: &str,
        run_as: &str,
        repositories: &[Option<SourceControlRepo>],
    ) -> Result<(), Refusal> {
        let scope = self.scope(workspace_id, run_as).await?;
        let unresolved = || {
            Refusal::new(
                "graphql_node",
                "The GitHub proxy could not tell which repository this mutation writes to: check \
                 the node id and retry, or use the REST API, whose path names the repository",
            )
        };
        if repositories.is_empty() {
            return Err(unresolved());
        }
        for repository in repositories {
            let repository = repository.as_ref().ok_or_else(unresolved)?;
            if !scope.allows_repo(repository) {
                return Err(Refusal::repo_scope(
                    repository.host(),
                    repository.owner(),
                    repository.name(),
                ));
            }
        }
        Ok(())
    }

    /// The refusal of a pull request API `write` to `repo`, checked as the
    /// REST request `rules` spells it.
    pub(crate) async fn check_pull_request(
        &self,
        rules: &dyn SourceControlPolicy,
        workspace_id: &str,
        run_as: &str,
        repo: &SourceControlRepo,
        write: PullRequestApiWrite,
    ) -> Result<(), Refusal> {
        let (method, path) = rules.pull_request_write(repo, write);
        let scope = self.scope(workspace_id, run_as).await?;
        rules.check_rest(&scope, method, &path, None)
    }

    /// Each pushed ref's refusal, in `commands` order; empty when every ref
    /// may be pushed.
    pub(crate) async fn check_push(
        &self,
        workspace_id: &str,
        run_as: &str,
        repository: &str,
        commands: &[push::RefUpdate],
    ) -> Vec<(String, Refusal)> {
        match self.scope(workspace_id, run_as).await {
            Ok(scope) => push::check(&scope, repository, commands),
            Err(refusal) => commands
                .iter()
                .map(|c| (c.name.clone(), refusal.clone()))
                .collect(),
        }
    }

    /// The capabilities a push of `commands` to `repository` uses, each once;
    /// a plain push when the Workspace's scope cannot be read.
    pub(crate) async fn push_capabilities(
        &self,
        workspace_id: &str,
        run_as: &str,
        repository: &str,
        commands: &[push::RefUpdate],
    ) -> Vec<SourceControlCapability> {
        let scope = self.scope(workspace_id, run_as).await.unwrap_or_default();
        let mut used = Vec::new();
        for update in commands {
            let capability = push::capability(&scope, repository, update);
            if !used.contains(&capability) {
                used.push(capability);
            }
        }
        used
    }

    /// Log `refusal` and say whether to act on it.
    pub(crate) fn refuses(&self, request: &Request<'_>, refusal: &Refusal) -> bool {
        let enforced = self.mode == ProxyPolicyMode::Enforce;
        warn!(
            proxy = request.proxy,
            sandbox_id = request.sandbox_id,
            workspace_id = request.workspace_id,
            method = request.method,
            path = %request.path,
            rule = refusal.rule,
            reason = %refusal.message,
            enforced,
            "Proxy request outside its policy"
        );
        enforced
    }
}
