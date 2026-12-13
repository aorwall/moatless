//! The Task access of a Sandbox: its founding Task's stored access, else,
//! until that Task is compiled, its Workspace's Sandbox profile.

use moatless_types::workspace::WorkspaceId;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_access::{Operation, Place, TaskAccess};
use moatless_core::decision_log::Decision;
use moatless_core::http_auth::{SandboxAccessError, SandboxAccessReader};
use moatless_core::sandbox_profiles::SandboxProfiles;
use moatless_ports::task::{TaskReader, TranscriptAppend};
use moatless_tasks::task::access::{AccessCompiler, Stored, TaskAccesses};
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
    tasks: Arc<dyn TaskReader>,
    messages: Arc<dyn TranscriptAppend>,
    /// `sandbox_id` to `workspace_id`. Never stale: a Sandbox keeps its
    /// Workspace for life.
    workspace_of: Cache<String, String>,
    stored: TaskAccesses,
    /// Compiles a stored access that no longer reads again, on first read.
    compiler: Arc<dyn AccessCompiler>,
    /// `sandbox_id` to its founding Task's stored access, the row keyed by
    /// the same id. Only a found value is cached; a stored access changes
    /// only at a backend start (`TaskAccesses::backfill`), and a config
    /// change restarts every replica, emptying this.
    compiled: Cache<String, TaskAccess>,
}

impl SandboxAccesses {
    /// The Workspace the Sandbox `sandbox_id` runs in, cached.
    async fn workspace(&self, sandbox_id: &str) -> Result<String, SandboxAccessError> {
        if let Some(workspace_id) = self.workspace_of.get(sandbox_id).await {
            return Ok(workspace_id);
        }
        let workspace_id = self
            .sandboxes
            .workspace_id(sandbox_id)
            .await?
            .ok_or_else(|| SandboxAccessError::NoSandbox(sandbox_id.to_string()))?;
        self.workspace_of
            .insert(sandbox_id.to_string(), workspace_id.clone())
            .await;
        Ok(workspace_id)
    }

    /// Every Sandbox's access, which its clearance reads in any deployment;
    /// [`Self::gated`] narrows it to the proxies' and REST gates.
    pub(crate) fn new(
        profiles: &SandboxProfiles,
        sandboxes: Arc<SandboxIngress>,
        workspaces: Arc<dyn WorkspaceResolver>,
        stored: TaskAccesses,
        compiler: Arc<dyn AccessCompiler>,
        tasks: Arc<dyn TaskReader>,
        messages: Arc<dyn TranscriptAppend>,
    ) -> Arc<Self> {
        Arc::new(Self {
            profiles: profiles.clone(),
            sandboxes,
            workspaces,
            tasks,
            messages,
            workspace_of: Cache::builder().max_capacity(10_000).build(),
            stored,
            compiler,
            compiled: Cache::builder().max_capacity(10_000).build(),
        })
    }

    /// `None` when no profile is sealed or lists `sourceControl` and
    /// `policies_declared` is false: every Sandbox then has open access with
    /// every proxy and capability, which refuses only what `sandbox_listener`
    /// already refuses, so the gates decide nothing.
    pub(crate) fn gated(self: &Arc<Self>, policies_declared: bool) -> Option<Arc<Self>> {
        let narrowed = self.profiles.iter().any(|(_, profile)| {
            profile.source_control.is_some() || profile.zone.as_ref().is_some_and(|z| z.sealed)
        });
        (policies_declared || narrowed).then(|| self.clone())
    }

    /// The access of a task in `workspace_id`.
    async fn of_workspace(&self, workspace_id: &str) -> Result<TaskAccess, StoreError> {
        let workspace = self
            .workspaces
            .resolve(&WorkspaceId::new(workspace_id))
            .await?;
        Ok(self
            .profiles
            .task_access(workspace.and_then(|w| w.profile).as_deref()))
    }

    /// The stored access of `sandbox_id`'s founding Task; `None` before it is
    /// compiled, which the caller then answers from the Workspace's profile.
    /// A value that does not read, or a failed query, is an error: falling
    /// back would run a Sealed Task on a wider profile's access.
    async fn stored(&self, sandbox_id: &str) -> Result<Option<TaskAccess>, StoreError> {
        if let Some(access) = self.compiled.get(sandbox_id).await {
            return Ok(Some(access));
        }
        match self
            .stored
            .stored_compiling(sandbox_id, self.compiler.as_ref())
            .await?
        {
            Stored::Compiled(access) => {
                self.compiled
                    .insert(sandbox_id.to_string(), (*access).clone())
                    .await;
                Ok(Some(*access))
            }
            Stored::Uncompiled => Ok(None),
            Stored::Unreadable(error) => Err(StoreError::new(format!(
                "the sandbox's stored Task access does not read: {error}"
            ))),
        }
    }

    /// Writes the decision-log line for `operation` by `scope`. Refuses
    /// nothing: the sealed lockdown is log-only for one release.
    pub(crate) async fn log(&self, gate: &'static str, scope: &SandboxScope, operation: Operation) {
        let access = match self.stored(&scope.sandbox).await {
            Ok(Some(access)) => Ok(access),
            Ok(None) => self.of_workspace(&scope.workspace).await,
            Err(error) => Err(error),
        };
        let access = match access {
            Ok(access) => access,
            Err(error) => {
                unread_access(gate, &scope.sandbox, operation, &error);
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
                unread_access(gate, sandbox_id, operation, &error);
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

impl SandboxAccesses {
    /// The access of the Sandbox `sandbox_id` when it is Sealed; `None` when
    /// it is open or cannot be read, which a gate then logs nothing more for.
    pub(crate) async fn sealed(&self, sandbox_id: &str) -> Option<TaskAccess> {
        SandboxAccessReader::access(self, sandbox_id)
            .await
            .inspect_err(
                |error| warn!(%error, sandbox_id, "Could not read the sandbox's Task access"),
            )
            .ok()
            .filter(TaskAccess::is_sealed)
    }
}

/// The decision-log line for an operation whose access could not be read:
/// a refusal, so it is in place when the lockdown enforces.
fn unread_access(
    gate: &'static str,
    sandbox_id: &str,
    operation: Operation,
    error: &dyn std::fmt::Display,
) {
    warn!(
        target: moatless_access::DECISION_LOG,
        gate,
        sandbox_id,
        ?operation,
        verdict = "refuse",
        enforced = false,
        %error,
        "Task access decision: the sandbox's Task access could not be read"
    );
}

/// Writes the decision-log line for `operation` at `place` by the Sandbox
/// `sandbox_id`, whose access is `access`. Refuses nothing, like
/// [`SandboxAccesses::log`]; `detail` names more of the place.
pub(crate) fn log_at(
    gate: &'static str,
    sandbox_id: &str,
    access: &TaskAccess,
    operation: Operation,
    place: Place<'_>,
    detail: &str,
) {
    let verdict = moatless_access::decide_at(access, operation, place);
    Decision {
        gate,
        sandbox_id,
        task_id: Some(sandbox_id),
        access,
        operation,
    }
    .record_at(&format!("{place:?} {detail}"), &verdict, false);
}

#[async_trait]
impl SandboxAccessReader for SandboxAccesses {
    async fn access(&self, sandbox_id: &str) -> Result<TaskAccess, SandboxAccessError> {
        if let Some(access) = self.stored(sandbox_id).await? {
            return Ok(access);
        }
        let workspace_id = self.workspace(sandbox_id).await?;
        Ok(self.of_workspace(&workspace_id).await?)
    }

    async fn members(
        &self,
        sandbox_id: &str,
        tree: bool,
    ) -> Result<Vec<String>, SandboxAccessError> {
        Ok(self.tasks.sandbox_members(sandbox_id, tree).await?)
    }

    async fn message_task(&self, message_id: &str) -> Result<Option<String>, SandboxAccessError> {
        Ok(self
            .messages
            .find_by_uuid(message_id)
            .await?
            .map(|origin| origin.task_id))
    }
}

/// Resolves the unresolved record labels, from before `0283`, a replica
/// predating it, or a writer whose access could not be read: each writing
/// Task's from its stored access, else its Workspace's profile, then page
/// records from their Artifacts. What it cannot resolve stays unresolved, is
/// counted and named in the log, and is retried at the next start.
pub(crate) async fn label_old_records(
    pool: moatless_core::db::DbPool,
    profiles: SandboxProfiles,
    workspaces: Arc<dyn WorkspaceResolver>,
    cancel: tokio_util::sync::CancellationToken,
) {
    use moatless_tasks::record_access as labels;
    let writers = match labels::unresolved_writers(&pool).await {
        Ok(writers) => writers,
        Err(error) => {
            warn!(%error, "Could not read which Tasks wrote unresolved records");
            return;
        }
    };
    let of_workspace = labels::WorkspaceIsolation::new(workspaces, profiles);
    let mut labelled = 0;
    for writer in writers {
        if cancel.is_cancelled() {
            return;
        }
        let isolation = match labels::stored_isolation(&writer) {
            Some(isolation) => isolation,
            None => of_workspace.of(writer.workspace_id.as_deref()).await,
        };
        match labels::label_written_by(&pool, &writer.task_id, &isolation).await {
            Ok(count) => labelled += count,
            Err(error) => {
                warn!(%error, task_id = %writer.task_id, "Could not resolve the Task's record labels");
            }
        }
    }
    let pages = labels::label_page_records(&pool)
        .await
        .inspect_err(|error| warn!(%error, "Could not resolve the page records' labels"))
        .unwrap_or_default();
    match labels::count_unresolved(&pool).await {
        Ok(unresolved) => {
            tracing::info!(
                labelled,
                pages,
                unresolved,
                "Resolved the record labels it could"
            );
            if unresolved > 0 {
                report_unresolved(&pool).await;
            }
        }
        Err(error) => warn!(%error, "Could not count the unresolved record labels"),
    }
}

/// How many unresolved records one startup names in the log.
const REPORTED_UNRESOLVED: i64 = 200;

/// Logs each record still unresolved, for an admin to relabel by hand. A
/// guessed label could widen a Sealed record, or hide one from the Trusted
/// Task that wrote it, so the backfill deliberately leaves them.
async fn report_unresolved(pool: &moatless_core::db::DbPool) {
    match moatless_tasks::record_access::unresolved_records(pool, REPORTED_UNRESOLVED).await {
        Ok(records) => {
            for record in records {
                warn!(
                    table = %record.table_name,
                    id = %record.id,
                    scope_kind = %record.scope_kind,
                    scope_id = %record.scope_id,
                    name = %record.name,
                    "Record label unresolved: relabel it by hand"
                );
            }
        }
        Err(error) => warn!(%error, "Could not list the unresolved record labels"),
    }
}
