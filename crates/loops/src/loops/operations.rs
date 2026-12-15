//! The Loop operations a host drives: mutation policy, state transitions, and
//! the access-filtered reads the HTTP surface projects.

use std::sync::Arc;

use super::dao::LoopDao;
use super::firing::loop_firing::{Firing, FiringPorts};
use super::models::{LoopAgentChoice, LoopListFilter, LoopRecord, LoopSourceRow};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_ports::task::TaskOpenError;
use moatless_types::access_control::ScopeContext;

fn require_admin(ctx: &ScopeContext) -> Result<(), AdapterError> {
    if ctx.is_admin {
        Ok(())
    } else {
        Err(
            SharedAdapterError::AccessDenied("Only administrators can run Loops".to_string())
                .into(),
        )
    }
}

/// The Loop operations a host drives, over the private Loop store.
///
/// Built by [`crate::compose::LoopGraph::loops`].
pub struct Loops {
    store: Arc<LoopDao>,
}

impl Loops {
    pub(crate) fn new(store: Arc<LoopDao>) -> Self {
        Self { store }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn store(&self) -> &LoopDao {
        &self.store
    }

    /// See [`LoopDao::agent_choice`].
    pub async fn agent_choice(
        &self,
        loop_id: &str,
    ) -> Result<Option<LoopAgentChoice>, sqlx::Error> {
        self.store.agent_choice(loop_id).await
    }

    /// See [`LoopDao::name`].
    pub async fn name(&self, loop_id: &str) -> Result<Option<String>, sqlx::Error> {
        self.store.name(loop_id).await
    }

    /// See [`LoopDao::policy`].
    pub async fn policy(&self, loop_id: &str) -> Result<Option<String>, sqlx::Error> {
        self.store.policy(loop_id).await
    }

    /// The Loops an access-filtered caller may see.
    pub(crate) async fn list(
        &self,
        ctx: &ScopeContext,
        filter: LoopListFilter,
    ) -> Result<Vec<LoopRecord>, sqlx::Error> {
        self.store.list(ctx, filter).await
    }

    /// One Loop, or `None` when the caller's scope does not reach it.
    pub(crate) async fn get(
        &self,
        ctx: &ScopeContext,
        id: &str,
    ) -> Result<Option<LoopRecord>, sqlx::Error> {
        self.store.get(id, ctx).await
    }

    /// One Loop the caller's scope reaches, or `NotFound`.
    pub(crate) async fn load_for_auth(
        &self,
        ctx: &ScopeContext,
        id: &str,
    ) -> Result<LoopRecord, AdapterError> {
        self.get(ctx, id)
            .await?
            .ok_or_else(|| SharedAdapterError::NotFound(format!("Loop {id} not found")).into())
    }

    /// Fire the Loop now, as its schedule would, for an administrator, and
    /// return the Task that took the turn. Only a Loop Helm `loops` lists has
    /// a run-as user, so an unlisted Loop is refused here.
    pub async fn run_now(
        &self,
        ports: &FiringPorts,
        ctx: &ScopeContext,
        id: &str,
        message: Option<String>,
    ) -> Result<String, AdapterError> {
        require_admin(ctx)?;
        let record = self.load_for_auth(ctx, id).await?;
        if record.loop_.lifecycle.is_deleted() {
            return Err(SharedAdapterError::NotFound(format!("Loop {id} not found")).into());
        }
        let text = match (message.filter(|m| !m.trim().is_empty()), &record.source) {
            (Some(text), _) => text,
            (None, LoopSourceRow::Schedule(schedule)) => schedule.message_template.clone(),
            _ => {
                return Err(SharedAdapterError::BadRequest(
                    "Only a schedule Loop has a message to default to; pass one".to_string(),
                )
                .into());
            }
        };
        let route = self.store.find_loop_spawn_config(id).await?;
        let run_as_user_id = route.run_as_user_id.clone().ok_or_else(|| {
            SharedAdapterError::Conflict(
                "Loop has no run-as user; list it in the Helm `loops` first".to_string(),
            )
        })?;
        let firing = Firing {
            loop_id: id.to_string(),
            adapter_config: serde_json::json!({"message": text, "runBy": ctx.user_id}),
            text,
            run_as_user_id,
            requester: Some(ctx.user_id.clone()),
            active: record.loop_.lifecycle.is_active(),
            event_id: format!("run:{id}:{}", uuid::Uuid::new_v4()),
        };
        ports.fire(&route, &firing, &self.store).await.map_err(|e| {
            match e.downcast::<TaskOpenError>().map(|e| *e) {
                Ok(refused @ TaskOpenError::Refused(_)) => {
                    SharedAdapterError::Conflict(refused.to_string()).into()
                }
                Ok(e @ TaskOpenError::RepoNotFound(_)) => {
                    SharedAdapterError::NotFound(e.to_string()).into()
                }
                Ok(e @ TaskOpenError::BadRequest(_)) => {
                    SharedAdapterError::BadRequest(e.to_string()).into()
                }
                Ok(other) => SharedAdapterError::Internal(other.to_string()).into(),
                Err(other) => SharedAdapterError::Internal(other.to_string()).into(),
            }
        })
    }
}
