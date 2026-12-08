//! Fetch and reconcile Git-owned Loop declarations.

use super::error::LoopError;
use super::fetcher::{DriverLoopFetcher, LoopFetcher};
use super::models::ParsedLoop;
use super::parser::parse_loop;
use super::resolve::{ResolveOutcome, declared_agent_profile, managed_loop_input};
use crate::loops::activation::DeclaredLoopActivation;
use crate::loops::dao::LoopDao;
use moatless_adapter_model::connections::ConnectionRouting;
use moatless_api_schemas::loops::{LoopSyncSkip, LoopSyncSummary, LoopSyncWarning};
use moatless_core::access_policies::AccessPolicies;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::task::TagResolver;
use moatless_tasks::agent::catalog;
use moatless_types::access_control::ScopeContext;
use moatless_workspace_ports::WorkspaceResolver;
use moatless_workspace_types::repository::Repository;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::{debug, warn};

/// Reconciles a repository's committed loop declarations into the loop tables.
///
/// Holds the five ports the reconcile tree reads: adapter connections, loop
/// store, tags, workspaces, and the git-host token seam.
pub struct LoopSyncService {
    pub(super) fetcher: DriverLoopFetcher,
    pub(super) adapter_connections: Arc<ConnectionRouting>,
    pub(super) loops: Arc<LoopDao>,
    pub(super) tags: Arc<dyn TagResolver>,
    pub(super) workspaces: Arc<dyn WorkspaceResolver>,
    pub(super) git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    /// Applied after every reconcile so a newly synced Loop activates at once.
    pub(super) activation: Option<Arc<DeclaredLoopActivation>>,
    /// Checks each LOOP.md `policy` against the deployment's policies.
    pub(super) access_policies: Arc<AccessPolicies>,
}

impl LoopSyncService {
    /// Fetch, parse, and reconcile the loops declared in a repository. A
    /// repository with no resolved source control host returns an empty
    /// summary; a failed fetch is the caller's to surface or swallow.
    pub async fn sync_repo_loops_for(
        &self,
        repo: &Repository,
        ctx: &ScopeContext,
    ) -> Result<LoopSyncSummary, LoopError> {
        let Some(remote) = repo.remote.as_ref() else {
            return Ok(LoopSyncSummary::default());
        };
        if remote.host_repo.is_none() {
            warn!(
                repository_id = %repo.id,
                provider = ?repo.provider,
                "Loop sync needs a remote its provider resolves — skipping"
            );
            return Ok(LoopSyncSummary::default());
        }

        let token = self.resolve_token(ctx, remote).await;
        let files = self
            .fetcher
            .fetch_loop_files(remote, token.as_deref(), repo.default_branch.as_deref())
            .await?;

        let present = files
            .iter()
            .map(|file| file.dir_name.clone())
            .collect::<HashSet<_>>();
        let mut parsed = Vec::new();
        let mut parse_skips = Vec::new();
        for file in files {
            match parse_loop(&file.content, &file.dir_name) {
                Ok(loop_) => parsed.push(loop_),
                Err(reason) => parse_skips.push(LoopSyncSkip {
                    loop_name: file.dir_name,
                    reason: format!("{reason}; existing Loop preserved"),
                }),
            }
        }

        self.sync_loops_snapshot(repo, ctx, parsed, present, parse_skips)
            .await
    }

    /// Reconcile a set of already-parsed loops into the loop tables.
    ///
    /// Reconciles by `(source_repository_id, source_key)` and removes Git-owned
    /// rows whose Loop directory is confirmed absent.
    pub async fn sync_loops_for(
        &self,
        repo: &Repository,
        ctx: &ScopeContext,
        loops: Vec<ParsedLoop>,
    ) -> Result<LoopSyncSummary, LoopError> {
        let present = loops
            .iter()
            .map(|loop_| loop_.dir_name.clone())
            .collect::<HashSet<_>>();
        self.sync_loops_snapshot(repo, ctx, loops, present, Vec::new())
            .await
    }

    async fn sync_loops_snapshot(
        &self,
        repo: &Repository,
        ctx: &ScopeContext,
        loops: Vec<ParsedLoop>,
        present: HashSet<String>,
        parse_skips: Vec<LoopSyncSkip>,
    ) -> Result<LoopSyncSummary, LoopError> {
        let mut summary = LoopSyncSummary {
            skipped: parse_skips,
            ..LoopSyncSummary::default()
        };
        let mut desired = Vec::new();

        for parsed in &loops {
            if parsed.frontmatter.active.is_some() {
                summary.warnings.push(LoopSyncWarning {
                    loop_name: parsed.dir_name.clone(),
                    field: "active".to_string(),
                    message: "ignored: activation comes from the Helm `loops` list".to_string(),
                });
            }
            if parsed.frontmatter.run_as_user_id.is_some() {
                summary.warnings.push(LoopSyncWarning {
                    loop_name: parsed.dir_name.clone(),
                    field: "runAsUserId".to_string(),
                    message: "ignored: the run-as user comes from the Helm `loops` list"
                        .to_string(),
                });
            }
            // A model no catalog agent offers still runs, because `model` is a
            // pass-through to the agent CLI, so it warns here; one another agent
            // offers is a `Skipped` from `resolve_loop`.
            if let Some(model) = parsed.frontmatter.model.as_deref() {
                let agent_profile = declared_agent_profile(&parsed.frontmatter).ok();
                if let Some(agent_profile) = agent_profile.filter(|profile| {
                    !catalog::offers_model(*profile, model)
                        && !catalog::model_conflicts(*profile, model)
                }) {
                    summary.warnings.push(LoopSyncWarning {
                        loop_name: parsed.dir_name.clone(),
                        field: "model".to_string(),
                        message: format!(
                            "`{model}` is not one of the models `{agent_profile}` offers; passed to the agent as written"
                        ),
                    });
                }
            }
            if let Some(message) =
                super::resolve::unusable_policy(&parsed.frontmatter, &self.access_policies)
            {
                summary.warnings.push(LoopSyncWarning {
                    loop_name: parsed.dir_name.clone(),
                    field: "policy".to_string(),
                    message: format!("{message}; every Task the Loop opens is refused"),
                });
            }
            match self.resolve_loop(repo, parsed).await? {
                ResolveOutcome::Skipped(reason) => {
                    debug!(repository_id = %repo.id, loop = %parsed.dir_name, %reason, "Skipping loop");
                    summary.skipped.push(LoopSyncSkip {
                        loop_name: parsed.dir_name.clone(),
                        reason,
                    });
                }
                ResolveOutcome::Resolved(resolved) => {
                    desired.push(managed_loop_input(repo, ctx, parsed, &resolved));
                }
            }
        }

        let reconciled = self
            .loops
            .reconcile_managed_loops(&repo.id, &desired, &present)
            .await?;
        summary.created = reconciled.created;
        summary.updated = reconciled.updated;
        summary.removed = reconciled.removed;
        summary.overrides_skipped = reconciled.overrides_skipped;
        for skip in reconciled.skipped_overrides {
            let reason = if skip.deleted {
                "Git-origin Loop has a local deletion tombstone; the Helm `loops` apply resets it"
            } else if skip.source_absent {
                warn!(
                    repository_id = %repo.id,
                    loop = %skip.source_key,
                    "Overridden Loop's directory is gone from Git; the local override keeps the Loop"
                );
                "Loop directory no longer exists in Git, but a local override keeps the Loop; \
                 the Helm `loops` apply resets it"
            } else {
                "Git-origin Loop has a local override; the Helm `loops` apply resets it"
            };
            summary.skipped.push(LoopSyncSkip {
                loop_name: skip.source_key,
                reason: reason.to_string(),
            });
        }

        if let Some(activation) = &self.activation {
            activation.apply().await;
        }
        Ok(summary)
    }
}
