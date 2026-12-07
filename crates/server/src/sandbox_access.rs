//! The Task access of a Sandbox, read from its Workspace's Sandbox profile.

use std::sync::Arc;

use async_trait::async_trait;
use moatless_access::{Operation, TaskAccess};
use moatless_core::decision_log::Decision;
use moatless_core::http_auth::{SandboxAccessError, SandboxAccessReader};
use moatless_core::sandbox_profiles::SandboxProfiles;
use moatless_types::store::StoreError;
use moatless_workspace_ports::WorkspaceResolver;
use moka::future::Cache;
use tracing::warn;

use crate::proxy::caller::SandboxScope;
use crate::sandbox::lifecycle::SandboxIngress;

/// Reads each Sandbox's Task access and writes the proxies' decision-log lines.
pub(crate) struct SandboxAccesses {
    profiles: SandboxProfiles,
    sandboxes: Arc<SandboxIngress>,
    workspaces: Arc<dyn WorkspaceResolver>,
    /// `sandbox_id` to `workspace_id`. Never stale: a Sandbox keeps its
    /// Workspace for life.
    workspace_of: Cache<String, String>,
}

impl SandboxAccesses {
    /// `None` when no profile is sealed: every Sandbox then has open access,
    /// which refuses only what `sandbox_scope` already refuses.
    pub(crate) fn new(
        profiles: &SandboxProfiles,
        sandboxes: Arc<SandboxIngress>,
        workspaces: Arc<dyn WorkspaceResolver>,
    ) -> Option<Arc<Self>> {
        profiles.zones().any(|(_, zone)| zone.sealed).then(|| {
            Arc::new(Self {
                profiles: profiles.clone(),
                sandboxes,
                workspaces,
                workspace_of: Cache::builder().max_capacity(10_000).build(),
            })
        })
    }

    /// The access of a task in `workspace_id`.
    async fn of_workspace(&self, workspace_id: &str) -> Result<TaskAccess, StoreError> {
        let workspace = self.workspaces.resolve(workspace_id).await?;
        Ok(self
            .profiles
            .task_access(workspace.and_then(|w| w.profile).as_deref()))
    }

    /// Writes the decision-log line for `operation` by `scope`. Refuses
    /// nothing: the sealed lockdown is log-only for one release.
    pub(crate) async fn log(&self, gate: &'static str, scope: &SandboxScope, operation: Operation) {
        let access = match self.of_workspace(&scope.workspace).await {
            Ok(access) => access,
            Err(error) => {
                warn!(%error, gate, sandbox_id = %scope.sandbox, "Could not read the sandbox's Task access");
                return;
            }
        };
        let verdict = moatless_access::decide(&access, operation);
        Decision {
            gate,
            sandbox_id: &scope.sandbox,
            task_id: scope.task.as_deref(),
            access: &access,
            operation,
        }
        .record(&verdict, false);
    }

    /// Writes the decision-log line for `operation` on `task_id` by the
    /// Sandbox `sandbox_id`, a caller whose grant is already bound to it.
    /// Refuses nothing, like [`Self::log`].
    pub(crate) async fn log_sandbox(
        &self,
        gate: &'static str,
        sandbox_id: &str,
        task_id: &str,
        operation: Operation,
    ) {
        let access = match SandboxAccessReader::access(self, sandbox_id).await {
            Ok(access) => access,
            Err(error) => {
                warn!(%error, gate, sandbox_id, "Could not read the sandbox's Task access");
                return;
            }
        };
        let verdict = moatless_access::decide(&access, operation);
        Decision {
            gate,
            sandbox_id,
            task_id: Some(task_id),
            access: &access,
            operation,
        }
        .record(&verdict, false);
    }
}

#[async_trait]
impl SandboxAccessReader for SandboxAccesses {
    async fn access(&self, sandbox_id: &str) -> Result<TaskAccess, SandboxAccessError> {
        if let Some(workspace_id) = self.workspace_of.get(sandbox_id).await {
            return Ok(self.of_workspace(&workspace_id).await?);
        }
        let workspace_id = self
            .sandboxes
            .workspace_id(sandbox_id)
            .await?
            .ok_or_else(|| SandboxAccessError::NoSandbox(sandbox_id.to_string()))?;
        self.workspace_of
            .insert(sandbox_id.to_string(), workspace_id.clone())
            .await;
        Ok(self.of_workspace(&workspace_id).await?)
    }
}
