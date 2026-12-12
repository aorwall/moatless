//! Resizing a Sandbox within its ceiling: in place when the pod can take the
//! change, else by a rebuild the caller allowed.
//!
//! The size is stored on the `sandboxes` row before the runtime acts, and every
//! later plan applies it ([`crate::sizing::SandboxSizing::apply`]), so a
//! restart or a redeploy keeps it.

use tracing::Instrument;

use moatless_sandbox_runtime::operation::OperationKind;
use moatless_sandbox_runtime::runtime::{InPlaceOutcome, RuntimeError, RuntimeOperationContext};
use moatless_types::sandbox::{SandboxDesiredState, SandboxEventPayload, SandboxStatus};
use moatless_workspace_types::workspace::EffectiveCeiling;

use super::{Lifecycle, LifecycleError, SandboxId, TaskId, TaskIntent};
use crate::sizing::{CeilingExceeded, ResizeView, ResourceOverride, SandboxSize, check_ceiling};

/// A resize an agent asked for.
#[derive(Debug, Clone, Default)]
pub struct ResizeRequest {
    pub resources: ResourceOverride,
    /// Whether the resize may replace the pod, which ends the running turn.
    pub allow_rebuild: bool,
}

/// How a resize reached the Sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeMethod {
    /// The running pod took the new CPU and memory.
    InPlace,
    /// The pod was replaced.
    Rebuild,
    /// The Sandbox is not running; its next start applies the size.
    NextStart,
    /// The size was already in effect.
    None,
}

impl ResizeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InPlace => "in_place",
            Self::Rebuild => "rebuild",
            Self::NextStart => "next_start",
            Self::None => "none",
        }
    }
}

/// A finished resize.
#[derive(Debug, Clone)]
pub struct ResizeOutcome {
    pub method: ResizeMethod,
    pub current: SandboxSize,
    pub ceiling: EffectiveCeiling,
}

/// The size inputs of one Sandbox, for `moat tasks resources`.
#[derive(Debug, Clone)]
pub struct SandboxResources {
    pub current: SandboxSize,
    pub workspace_default: SandboxSize,
    pub ceiling: EffectiveCeiling,
    pub uses_pvc: bool,
}

/// Why a resize was refused or failed.
#[derive(Debug, thiserror::Error)]
pub enum ResizeError {
    #[error(transparent)]
    CeilingExceeded(CeilingExceeded),
    /// `storage` names a PVC, which a resize cannot grow.
    #[error("storage is a persistent volume claim and cannot be resized")]
    StorageNotResizable,
    /// The sandbox's node can never fit the new size, and the caller did not
    /// allow a rebuild. A rebuild schedules the pod anew; it stays pending
    /// until a node with room joins. The stored size is put back.
    #[error("this node cannot fit the new size; a rebuild moves the sandbox to a node that can")]
    Infeasible,
    /// The change needs a rebuild, and the caller did not allow one. The
    /// stored size is put back.
    #[error("{0}")]
    InPlaceUnavailable(&'static str),
    /// The pod took the patch but not yet the size, and refused to take the
    /// patch back. The new size stays stored, as the pod spec holds it.
    #[error(
        "the pod cannot take the new size now and the request could not be taken back; \
         the pod grows to it when the node has room"
    )]
    ResizePending,
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
}

impl Lifecycle {
    /// The Sandbox's current size, its Workspace default and its ceiling.
    pub async fn resources(&self, task_id: &str) -> Result<SandboxResources, LifecycleError> {
        let task_id = &TaskId::new(task_id);
        let intent = self.require_intent(task_id).await?;
        let view = self.resize_view(task_id, &intent.sandbox_id).await?;
        Ok(SandboxResources {
            current: view.current(),
            workspace_default: view.size(None),
            ceiling: view.ceiling.clone(),
            uses_pvc: view.uses_pvc,
        })
    }

    /// Resize the Task's Sandbox. Runs detached, like [`Self::redeploy`].
    pub async fn resize(
        &self,
        task_id: &str,
        request: ResizeRequest,
    ) -> Result<ResizeOutcome, ResizeError> {
        let me = self.clone();
        let id = TaskId::new(task_id);
        let span = Self::detached_span("resize", task_id);
        tokio::spawn(async move { me.op_resize(id, request).await }.instrument(span))
            .await
            .map_err(|join_err| {
                ResizeError::Lifecycle(LifecycleError::Interrupted {
                    task_id: task_id.to_string(),
                    reason: join_err.to_string(),
                })
            })?
    }

    async fn resize_view(
        &self,
        task_id: &TaskId,
        sandbox_id: &SandboxId,
    ) -> Result<ResizeView, LifecycleError> {
        let plan = self.plan.as_ref().ok_or_else(|| LifecycleError::Runtime {
            task_id: task_id.to_string(),
            source: RuntimeError::Infrastructure("sandbox plan knowledge unavailable".to_string()),
        })?;
        plan.resize_view(sandbox_id)
            .await
            .map_err(|source| LifecycleError::Runtime {
                task_id: task_id.to_string(),
                source,
            })
    }

    async fn store_override(
        &self,
        task_id: &TaskId,
        sandbox_id: &SandboxId,
        resource_override: Option<&ResourceOverride>,
    ) -> Result<(), LifecycleError> {
        let Some(plan) = self.plan.as_ref() else {
            return Ok(());
        };
        plan.set_resource_override(sandbox_id, resource_override)
            .await
            .map_err(|source| LifecycleError::Runtime {
                task_id: task_id.to_string(),
                source,
            })
    }

    /// Held under `Redeploy` rather than its own `OperationKind`: a resize may
    /// end in a redeploy, and a new kind would have to be taught to the
    /// marker, classify and reconciler paths. The in-place call writes no
    /// marker, as `op_archive_storage` writes none.
    #[tracing::instrument(skip_all, fields(task_id = %task_id, op = "resize"))]
    async fn op_resize(
        self,
        task_id: TaskId,
        request: ResizeRequest,
    ) -> Result<ResizeOutcome, ResizeError> {
        let kind = OperationKind::Redeploy;
        let intent = self.require_intent(&task_id).await?;
        let _guard = self.acquire(&intent.sandbox_id, kind).await?;
        Self::guard_toward_running(&task_id, kind, &intent)?;

        let view = self.resize_view(&task_id, &intent.sandbox_id).await?;
        if let Err(exceeded) = check_ceiling(&view.ceiling, &request.resources) {
            moatless_sandbox_runtime::metrics::record_resize("none", "refused");
            return Err(ResizeError::CeilingExceeded(exceeded));
        }
        if request.resources.storage.is_some() && view.uses_pvc {
            moatless_sandbox_runtime::metrics::record_resize("none", "refused");
            return Err(ResizeError::StorageNotResizable);
        }

        let previous = view.stored.clone();
        let next = previous
            .clone()
            .unwrap_or_default()
            .merged(&request.resources);
        let before = view.size(previous.as_ref());
        let after = view.size(Some(&next));
        let outcome = |method| ResizeOutcome {
            method,
            current: after.clone(),
            ceiling: view.ceiling.clone(),
        };
        if before == after {
            moatless_sandbox_runtime::metrics::record_resize("none", "applied");
            return Ok(outcome(ResizeMethod::None));
        }

        let running = intent.desired_state == SandboxDesiredState::Running;
        let in_place = before.grows_in_place_to(&after);
        if running && !in_place && !request.allow_rebuild {
            moatless_sandbox_runtime::metrics::record_resize("rebuild", "in_place_unavailable");
            return Err(ResizeError::InPlaceUnavailable(
                "this change needs a rebuild, which ends the running turn",
            ));
        }

        self.store_override(&task_id, &intent.sandbox_id, Some(&next))
            .await?;
        let generation = self.allocate(&intent.sandbox_id).await?;

        let (method, status) = if !running {
            (ResizeMethod::NextStart, SandboxStatus::Stopped)
        } else if in_place {
            let ctx = RuntimeOperationContext::new(generation);
            match self
                .runtime
                .resize_in_place(intent.sandbox_id.as_str(), ctx)
                .await
            {
                Ok(InPlaceOutcome::Applied) => (ResizeMethod::InPlace, SandboxStatus::Ready),
                // `Infeasible` speaks for this node only, so a rebuild may
                // still place the pod on one that fits.
                Ok(other) if request.allow_rebuild => {
                    tracing::info!(
                        outcome = other.as_str(),
                        "in-place resize did not apply, rebuilding"
                    );
                    (
                        ResizeMethod::Rebuild,
                        self.rebuild(&task_id, &intent).await?,
                    )
                }
                Ok(InPlaceOutcome::Infeasible) => {
                    // `None`: a size this node cannot fit never stays stored, or
                    // the next restart may build a pod that cannot schedule.
                    self.undo_in_place(&task_id, &intent, previous.as_ref(), None, ctx)
                        .await?;
                    moatless_sandbox_runtime::metrics::record_resize("in_place", "infeasible");
                    return Err(ResizeError::Infeasible);
                }
                Ok(other) => {
                    if other == InPlaceOutcome::Unsupported {
                        self.store_override(&task_id, &intent.sandbox_id, previous.as_ref())
                            .await?;
                    } else {
                        self.undo_in_place(&task_id, &intent, previous.as_ref(), Some(&next), ctx)
                            .await?;
                    }
                    moatless_sandbox_runtime::metrics::record_resize(
                        "in_place",
                        "in_place_unavailable",
                    );
                    tracing::info!(outcome = other.as_str(), "in-place resize did not apply");
                    return Err(ResizeError::InPlaceUnavailable(
                        "the pod cannot take this change in place; it needs a rebuild, which ends the running turn",
                    ));
                }
                Err(source) => {
                    self.undo_in_place(&task_id, &intent, previous.as_ref(), Some(&next), ctx)
                        .await?;
                    moatless_sandbox_runtime::metrics::record_resize("in_place", "failed");
                    return Err(LifecycleError::Runtime {
                        task_id: task_id.to_string(),
                        source,
                    }
                    .into());
                }
            }
        } else {
            (
                ResizeMethod::Rebuild,
                self.rebuild(&task_id, &intent).await?,
            )
        };

        moatless_sandbox_runtime::metrics::record_resize(method.as_str(), "applied");
        let payload = SandboxEventPayload {
            message: resize_message(&before, &after, method),
            lifecycle_event: Some("sandbox_resized".to_string()),
            ..Default::default()
        };
        self.events
            .publish_payload(
                task_id.as_str(),
                &format!("sandbox:{task_id}:{generation}:resized"),
                status,
                &payload,
            )
            .await;
        Ok(outcome(method))
    }

    /// Store `previous` and send it to the pod, where a deferred patch would
    /// still apply. If the pod refuses it (1.33 will not lower a memory limit),
    /// store `pending`, which the spec now holds, and fail with
    /// [`ResizeError::ResizePending`]; with no `pending`, `previous` stays.
    async fn undo_in_place(
        &self,
        task_id: &TaskId,
        intent: &TaskIntent,
        previous: Option<&ResourceOverride>,
        pending: Option<&ResourceOverride>,
        ctx: RuntimeOperationContext,
    ) -> Result<(), ResizeError> {
        let sandbox_id = &intent.sandbox_id;
        self.store_override(task_id, sandbox_id, previous).await?;
        // Any outcome but a refusal or an error means the pod spec asks for the
        // old size again, which is what the row now holds.
        let refused = match self.runtime.resize_in_place(sandbox_id.as_str(), ctx).await {
            Ok(InPlaceOutcome::Unsupported) => "refused".to_string(),
            Ok(_) => return Ok(()),
            Err(error) => error.to_string(),
        };
        tracing::warn!(outcome = %refused, "the pod did not take the old size back");
        let Some(next) = pending else { return Ok(()) };
        self.store_override(task_id, sandbox_id, Some(next)).await?;
        moatless_sandbox_runtime::metrics::record_resize("in_place", "pending");
        Err(ResizeError::ResizePending)
    }

    /// Replace the pod from a plan that already carries the new size, under
    /// the guard the caller holds. The stored size stays on failure: it
    /// describes the pod the reconciler converges to.
    async fn rebuild(
        &self,
        task_id: &TaskId,
        intent: &TaskIntent,
    ) -> Result<SandboxStatus, ResizeError> {
        match self
            .run_toward_running(task_id, OperationKind::Redeploy, intent)
            .await
        {
            Ok(outcome) => Ok(outcome.observed.sandbox_status()),
            Err(e) => {
                moatless_sandbox_runtime::metrics::record_resize("rebuild", "failed");
                Err(e.into())
            }
        }
    }
}

/// `memory 8Gi → 16Gi, cpu 4 → 6 (in place)`: what the activity row shows.
fn resize_message(before: &SandboxSize, after: &SandboxSize, method: ResizeMethod) -> String {
    fn change<T: PartialEq + std::fmt::Display>(
        name: &str,
        from: Option<&T>,
        to: Option<&T>,
        out: &mut Vec<String>,
    ) {
        if from != to {
            let show = |v: Option<&T>| v.map_or_else(|| "default".to_string(), ToString::to_string);
            out.push(format!("{name} {} → {}", show(from), show(to)));
        }
    }
    let mut changes = Vec::new();
    change(
        "cpu",
        before.cpu_limit.as_ref(),
        after.cpu_limit.as_ref(),
        &mut changes,
    );
    change(
        "memory",
        before.memory_limit.as_ref(),
        after.memory_limit.as_ref(),
        &mut changes,
    );
    change(
        "storage",
        before.storage.as_ref(),
        after.storage.as_ref(),
        &mut changes,
    );
    if before.docker_access != after.docker_access {
        changes.push(format!(
            "docker {} → {}",
            before.docker_access, after.docker_access
        ));
    }
    let method = match method {
        ResizeMethod::InPlace => "in place",
        ResizeMethod::Rebuild => "rebuild",
        ResizeMethod::NextStart => "on next start",
        ResizeMethod::None => "no change",
    };
    format!("{} ({method})", changes.join(", "))
}
