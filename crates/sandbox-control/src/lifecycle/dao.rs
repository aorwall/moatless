//! Postgres [`LifecycleDao`] — durable intent, generation allocation, and the
//! commit-before-publication completion commit.
//!
//! The atomic intent write collapses desired state, stop reason, retention, and
//! the correlation marker into **one** statement, so readers never see partial
//! intent. `commit_fact_and_clear_marker` persists the terminal fact and clears
//! the marker in one transaction, so the deterministic event id is never live
//! without its persisted fact.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::sizing::ResourceOverride;
use moatless_core::db::DbPool;
use moatless_core::db_enum::{decode_optional, decode_required};
use moatless_types::sandbox::{
    STOPPED_TOKEN_DRAIN_SECS, SandboxDesiredState, SandboxStopReason, sandbox_intent_epoch,
};

use super::events::LifecycleEvent;
use super::ids::{SandboxId, TaskId};
use super::orchestrator::{OutstandingCommand, StoreError, TaskIntent};
use super::reconciler::SandboxMember;
use super::token_generation::DriverChange;
use moatless_sandbox_runtime::observation_events::EventFact;
use moatless_sandbox_runtime::operation::{
    CorrelationMarker, IntentEffect, OperationGeneration, OperationKind,
};
use moatless_types::sandbox::{ArchiveRetention, SandboxPressure};
use moatless_types::task::TaskStatus;

/// What a Sandbox's pod is built from, all of it off the `sandboxes` row.
///
/// [`Self::acting_user_id`] is the identity the pod's tokens are minted for;
/// `run_as_user_id` is the identity the pod acts as outward for git-host
/// credentials and delivered plugins.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SandboxShape {
    pub workspace_id: String,
    pub owner_user_id: Option<String>,
    /// Holds the owner when nothing pinned another identity: the row is
    /// written `Task > Workspace > owner`. See [`Self::pinned_run_as`].
    pub run_as_user_id: Option<String>,
    /// Whether the Task pins a run-as, even one equal to the owner.
    pub run_as_pinned: bool,
    /// The person whose message started the current turn.
    pub driver_user_id: Option<String>,
    /// The founding Task's Reporter.
    pub reporter_user_id: Option<String>,
    /// Whether the Sandbox's founding Task is public, which grants its driver
    /// write.
    pub public: bool,
    /// Whether a Loop opened the Sandbox's founding Task.
    pub loop_opened: bool,
    pub branch: Option<String>,
    pub headless: bool,
    pub agent_profile: Option<String>,
    pub use_tmux: bool,
    /// Extra node labels for the pod, already resolved Loop-over-Workspace at
    /// Sandbox creation so a pod rebuild keeps the placement it started with.
    pub node_selector: Option<sqlx::types::Json<BTreeMap<String, String>>>,
    /// Stop as soon as the agent run finishes, instead of holding the pod for
    /// the idle TTL. Set from the Loop that opened the Sandbox.
    pub stop_when_done: bool,
    /// The generation a task token for this Sandbox is minted at. See
    /// [`moatless_core::sandbox_jwt::check_generation`].
    pub token_generation: i64,
    /// Until when a token one generation behind still verifies.
    pub previous_tokens_until: Option<DateTime<Utc>>,
    /// See [`LifecycleDao::set_resource_override`].
    pub resource_override: Option<sqlx::types::Json<ResourceOverride>>,
}

impl SandboxShape {
    /// The person the Sandbox acts for: its driver, else its owner.
    pub fn acting_user_id(&self) -> Option<&str> {
        self.driver_user_id
            .as_deref()
            .or(self.owner_user_id.as_deref())
    }

    /// The run-as identity pinned over the Sandbox's people, `None` when the
    /// row only holds its owner: the driver replaces the owner, not a pin.
    pub fn pinned_run_as(&self) -> Option<&str> {
        self.run_as_user_id
            .as_deref()
            .filter(|run_as| self.run_as_pinned || Some(*run_as) != self.owner_user_id.as_deref())
    }
}

/// One Sandbox the reconciler should look at, named by the Task that represents
/// it, plus when work was last queued for it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ReconcileCandidate {
    pub task_id: String,
    pub pending_work_at: Option<DateTime<Utc>>,
}

/// The atomic intent write — desired state, reason, retention, and the
/// correlation marker, all in one statement/transaction so readers never
/// observe partial intent.
#[derive(Debug, Clone)]
pub struct IntentWrite {
    pub desired_state: SandboxDesiredState,
    pub stop_reason: Option<SandboxStopReason>,
    pub retention: Option<ArchiveRetention>,
    pub marker: CorrelationMarker,
}

/// Durable intent persistence + generation allocation.
#[async_trait]
pub trait LifecycleDao: Send + Sync {
    async fn load(&self, task_id: &TaskId) -> Result<Option<TaskIntent>, StoreError>;

    /// DB-derived reconciler candidates for the reconciler to check.
    ///
    /// Tasks that desire Running, Sandboxes with an incomplete operation
    /// marker, and Sandboxes with queued work, unioned with the observed fleet
    /// to decide what diverged.
    async fn reconcile_candidates(&self) -> Result<Vec<ReconcileCandidate>, StoreError>;

    /// All open/error Task members of Sandboxes that durably desire Running.
    /// Used by the reconciler to rebuild in-pod member contexts after a pod
    /// restart from DB truth, not process memory.
    async fn running_sandbox_members(&self) -> Result<Vec<SandboxMember>, StoreError>;

    /// Whether another active Task still points at the same Sandbox.
    ///
    /// A member close/delete may stop that member's agent, but runtime
    /// resources belong to the Sandbox and stay while any open/error peer is
    /// still attached.
    async fn has_other_active_members(
        &self,
        sandbox_id: &SandboxId,
        task_id: &TaskId,
    ) -> Result<bool, StoreError>;

    /// The Sandbox's pod shape and access-control pair. Absent when the Sandbox
    /// has no row, which is a Sandbox that was never created.
    async fn sandbox_shape(&self, sandbox_id: &str) -> Result<Option<SandboxShape>, StoreError>;

    /// Allocate the next durable operation generation for the Sandbox.
    async fn allocate_generation(
        &self,
        sandbox_id: &SandboxId,
    ) -> Result<OperationGeneration, StoreError>;

    /// Atomically persist intent + marker. Returns whether intent actually
    /// changed (desired state, stop reason, or retention).
    async fn persist_intent(
        &self,
        sandbox_id: &SandboxId,
        write: &IntentWrite,
    ) -> Result<IntentEffect, StoreError>;

    /// Persist a full deterministic terminal fact and clear the marker.
    ///
    /// One transaction; the caller publishes only after this returns `Ok`. A
    /// `Stopped` or `Removed` fact, not a failed stop, also ends the Sandbox's
    /// tokens [`STOPPED_TOKEN_DRAIN_SECS`] later.
    async fn commit_fact_and_clear_marker(
        &self,
        sandbox_id: &SandboxId,
        task_id: &TaskId,
        event: &LifecycleEvent,
    ) -> Result<(), StoreError>;

    /// Clear the marker synchronously — used for an `Unchanged` + `NoOp`
    /// against an already-converged target, where no completion fact will ever
    /// exist for the generation.
    async fn clear_marker(
        &self,
        sandbox_id: &SandboxId,
        generation: OperationGeneration,
    ) -> Result<(), StoreError>;

    /// When each of `task_ids` entered `Stopped`, for the subset stopped now
    /// and still owning storage.
    ///
    /// Excludes a Task with no Sandbox row (never had storage) and one already
    /// reclaimed (would otherwise be re-offered every cycle).
    async fn stopped_with_storage(
        &self,
        task_ids: &[String],
    ) -> Result<Vec<(String, DateTime<Utc>)>, StoreError>;

    /// Record that the Sandbox's storage was reclaimed, removing it from
    /// [`Self::stopped_with_storage`] until a start provisions a fresh volume.
    async fn mark_storage_reclaimed(&self, sandbox_id: &SandboxId) -> Result<(), StoreError>;

    /// Record how many `moat cmd` commands `task_id`, a Member of its
    /// Sandbox, is running, as the pod last reported. Absolute, so a missed
    /// report is corrected by the next.
    ///
    /// Notifies the Member's listing only when its count crosses zero: the
    /// sidebar renders "is anything running", and a 2→3 move wakes no client.
    async fn record_running_commands(&self, task_id: &str, running: i32) -> Result<(), StoreError>;

    /// Store the size the agent resized the Sandbox to, `None` to go back to
    /// the Workspace's sizing. Every later plan applies it, so it lasts for
    /// the life of the task.
    async fn set_resource_override(
        &self,
        sandbox_id: &SandboxId,
        resource_override: Option<&ResourceOverride>,
    ) -> Result<(), StoreError>;

    /// Mirror the commands a pod says still owe its agent an outcome, on a
    /// row no failed workspace-snapshot restore touches, so a replacement
    /// can name them.
    ///
    /// Absolute, like [`Self::record_running_commands`]; `revision` is the
    /// pod registry lock's counter, and a lower-or-equal call is dropped.
    async fn record_unreported_commands(
        &self,
        task_id: &str,
        commands: &[OutstandingCommand],
        revision: i64,
    ) -> Result<(), StoreError>;

    /// Read the stored set and clear it in one statement, so a pod announces
    /// the loss exactly once however many times it restarts.
    async fn take_unreported_commands(
        &self,
        task_id: &str,
    ) -> Result<Vec<OutstandingCommand>, StoreError>;

    /// Store what the pod of `task_id`'s Sandbox last reported, or delete the
    /// row when it is calm. Absolute, like [`Self::record_running_commands`].
    /// A report naming no Sandbox writes nothing.
    async fn record_pressure(
        &self,
        task_id: &str,
        pressure: &SandboxPressure,
    ) -> Result<(), StoreError>;

    /// Advance the Sandbox's task-token generation and return the new value
    /// with the user its tokens are minted for, absent when the Sandbox has
    /// no row.
    async fn bump_token_generation(
        &self,
        sandbox_id: &str,
    ) -> Result<Option<(i64, Option<String>)>, StoreError>;

    /// Make `user_id` the Sandbox's driver, or clear it back to the owner
    /// when `None`, and advance its generation in one statement. `None` when
    /// the Sandbox already acts for that person or has no row.
    async fn switch_driver(
        &self,
        sandbox_id: &str,
        user_id: Option<&str>,
    ) -> Result<Option<DriverChange>, StoreError>;
}

/// Postgres-backed lifecycle store over the main pool.
pub struct PgLifecycleDao {
    pool: DbPool,
}

impl PgLifecycleDao {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }
}

/// The statement that clears the correlation marker
/// (`kind/generation/started_at`). Shared by the standalone clear and the
/// completion transaction so the two cannot drift.
const CLEAR_MARKER_SQL: &str = r#"UPDATE sandboxes SET
       operation_kind = NULL,
       operation_generation = NULL,
       operation_started_at = NULL,
       updated_at = NOW()
   WHERE sandbox_id = $1 AND operation_generation = $2"#;

/// Clear the correlation marker on `executor`. Generic over the executor so the
/// completion transaction (`&mut tx`) and the standalone clear (`&pool`) issue
/// one and the same statement.
async fn clear_marker_on<'e, E>(
    executor: E,
    sandbox_id: &SandboxId,
    generation: OperationGeneration,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(CLEAR_MARKER_SQL)
        .bind(sandbox_id)
        .bind(generation.value())
        .execute(executor)
        .await
        .map(|_| ())
}

/// The labels of the commands in `commands` still at work, in their order.
/// `queued` and `running` are the pod's non-terminal states, the same two
/// `listed_dao` names when it lists them.
fn running_labels(commands: &[OutstandingCommand]) -> Vec<&str> {
    commands
        .iter()
        .filter(|command| matches!(command.state.as_str(), "queued" | "running"))
        .map(|command| command.label.as_str())
        .collect()
}

/// Tell each Task's conversation and listing row that it moved: every
/// conversation record ahead of any listing allocation, per the lock order in
/// `moatless_core::change_feed`.
async fn record_changes(
    conn: &mut sqlx::PgConnection,
    task_ids: &[&str],
    what: &str,
) -> Result<(), StoreError> {
    for task_id in task_ids {
        moatless_core::change_feed::conversation::record_session_change(conn, task_id)
            .await
            .map_err(|e| {
                StoreError::with_source(format!("record conversation change for {what}"), e)
            })?;
    }
    for task_id in task_ids {
        moatless_core::change_feed::listing::record_change(conn, task_id)
            .await
            .map_err(|e| StoreError::with_source(format!("record listing change for {what}"), e))?;
    }
    Ok(())
}

/// Reconstruct the persisted correlation marker from its three columns. Present
/// iff `sandbox_operation_kind` is set.
fn marker_from_columns(
    kind: Option<String>,
    generation: Option<i64>,
    started_at: Option<DateTime<Utc>>,
) -> Option<CorrelationMarker> {
    match (kind, generation, started_at) {
        (Some(kind), Some(generation), Some(started_at)) => OperationKind::from_db_str(&kind)
            .map(|kind| CorrelationMarker::new(kind, OperationGeneration(generation), started_at)),
        _ => None,
    }
}

#[async_trait]
impl LifecycleDao for PgLifecycleDao {
    async fn load(&self, task_id: &TaskId) -> Result<Option<TaskIntent>, StoreError> {
        // Left join: a Task with no Sandbox row is not TaskNotFound — it reads as
        // converged Stopped (never requested) with an epoch intent timestamp and
        // no owner, which only an admin can reach.
        let row: Option<(
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
            Option<bool>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<DateTime<Utc>>,
            Option<DateTime<Utc>>,
        )> = sqlx::query_as(
            r#"SELECT
                t.status,
                t.visibility,
                s.owner_user_id,
                t.reporter_user_id,
                CASE WHEN jsonb_typeof(t.access->'sealed') = 'object'
                     THEN COALESCE(t.access->>'profile', '') END AS sealed_profile,
                COALESCE(t.sandbox_id, t.task_id) AS sandbox_id,
                COALESCE(t.workspace_id, 'ws_' || t.repository_id) AS workspace_id,
                s.headless,
                s.desired_state,
                s.stop_reason,
                s.archive_retention,
                s.operation_kind,
                s.operation_generation,
                s.operation_started_at,
                s.desired_state_updated_at
            FROM tasks t
            LEFT JOIN sandboxes s ON s.sandbox_id = COALESCE(t.sandbox_id, t.task_id)
            WHERE t.task_id = $1"#,
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("load lifecycle intent", e))?;

        row.map(
            |(
                status,
                visibility,
                owner_user_id,
                reporter_user_id,
                sealed_profile,
                sandbox_id,
                workspace_id,
                headless,
                desired_state,
                stop_reason,
                retention,
                op_kind,
                op_generation,
                op_started_at,
                desired_state_updated_at,
            )| {
                Ok::<_, sqlx::Error>(TaskIntent {
                    status: decode_required("status", status)?,
                    visibility: decode_required("visibility", visibility)?,
                    // No Sandbox row leaves it ownerless, which reads as
                    // reachable by an admin and nobody else.
                    owner_user_id,
                    reporter_user_id,
                    sealed_profile,
                    sandbox_id: SandboxId::new(sandbox_id),
                    workspace_id,
                    headless: headless.unwrap_or(false),
                    desired_state: decode_optional("desired_state", desired_state)?
                        .unwrap_or(SandboxDesiredState::Stopped),
                    stop_reason: decode_optional("stop_reason", stop_reason)?,
                    retention: retention.as_deref().and_then(ArchiveRetention::from_db_str),
                    marker: marker_from_columns(op_kind, op_generation, op_started_at),
                    desired_state_updated_at: desired_state_updated_at
                        .unwrap_or_else(sandbox_intent_epoch),
                })
            },
        )
        .transpose()
        .map_err(|e| StoreError::with_source("load lifecycle intent", e))
    }

    async fn reconcile_candidates(&self) -> Result<Vec<ReconcileCandidate>, StoreError> {
        // Desired-running ∪ incomplete-marker ∪ pending-work sandboxes (the
        // last arm wakes one whose pod is down: the fact lives on the row).
        // One candidate per sandbox, not per task — lifecycle ops lock on
        // `sandbox_id`, so a second member would only contend the same lock.
        // The task with the work is found via `PendingWorkReader` separately.
        sqlx::query_as(
            r#"SELECT DISTINCT ON (s.sandbox_id) t.task_id, s.pending_work_at
               FROM sandboxes s
               JOIN tasks t ON t.sandbox_id = s.sandbox_id
               WHERE (s.desired_state = 'running' AND t.status = ANY($1))
                  OR (s.pending_work_at IS NOT NULL AND t.status = ANY($1))
                  OR s.operation_generation IS NOT NULL
               ORDER BY s.sandbox_id, t.created_at_db NULLS LAST, t.task_id"#,
        )
        .bind(&TaskStatus::LIVE_WIRE[..])
        .fetch_all(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("load reconcile candidates", e))
    }

    async fn running_sandbox_members(&self) -> Result<Vec<SandboxMember>, StoreError> {
        let rows: Vec<SandboxMember> = sqlx::query_as(
            r#"SELECT
                   t.task_id,
                   s.sandbox_id,
                   COALESCE(t.checkout_mode, 'shared') AS checkout_mode,
                   t.agent_profile
               FROM sandboxes s
               JOIN tasks t ON t.sandbox_id = s.sandbox_id
               WHERE s.desired_state = 'running'
                 AND t.status = ANY($1)
               ORDER BY s.sandbox_id, t.created_at_db NULLS LAST, t.task_id"#,
        )
        .bind(&TaskStatus::LIVE_WIRE[..])
        .fetch_all(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("load running sandbox members", e))?;

        Ok(rows)
    }

    async fn has_other_active_members(
        &self,
        sandbox_id: &SandboxId,
        task_id: &TaskId,
    ) -> Result<bool, StoreError> {
        sqlx::query_scalar(
            r#"SELECT EXISTS (
                   SELECT 1
                   FROM tasks
                   WHERE sandbox_id = $1
                     AND task_id <> $2
                     AND status = ANY($3)
               )"#,
        )
        .bind(sandbox_id)
        .bind(task_id)
        .bind(&TaskStatus::LIVE_WIRE[..])
        .fetch_one(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("load active sandbox peers", e))
    }

    async fn sandbox_shape(&self, sandbox_id: &str) -> Result<Option<SandboxShape>, StoreError> {
        sqlx::query_as(
            r#"SELECT s.workspace_id, s.owner_user_id, s.run_as_user_id,
                      (t.run_as_user_id IS NOT NULL) AS run_as_pinned,
                      s.driver_user_id, t.reporter_user_id,
                      COALESCE(t.visibility = 'public', false) AS public,
                      (t.loop_id IS NOT NULL) AS loop_opened,
                      s.branch, s.headless, s.agent_profile, s.use_tmux,
                      s.node_selector, s.stop_when_done, s.token_generation,
                      s.previous_tokens_until, s.resource_override
               FROM sandboxes s
               LEFT JOIN tasks t ON t.task_id = s.sandbox_id
               WHERE s.sandbox_id = $1"#,
        )
        .bind(sandbox_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("load sandbox shape", e))
    }

    async fn allocate_generation(
        &self,
        sandbox_id: &SandboxId,
    ) -> Result<OperationGeneration, StoreError> {
        // Task creation writes the Sandbox row, so allocation only increments.
        // Serialized per Sandbox by the lifecycle lock, so no concurrent
        // allocation races.
        let seq: Option<i64> = sqlx::query_scalar(
            r#"UPDATE sandboxes
                  SET operation_seq = operation_seq + 1,
                      updated_at = NOW()
                WHERE sandbox_id = $1
            RETURNING operation_seq"#,
        )
        .bind(sandbox_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("allocate operation generation", e))?;

        seq.map(OperationGeneration).ok_or_else(|| {
            StoreError::new(format!(
                "sandbox {sandbox_id} has no row allocating generation"
            ))
        })
    }

    async fn persist_intent(
        &self,
        sandbox_id: &SandboxId,
        write: &IntentWrite,
    ) -> Result<IntentEffect, StoreError> {
        // The founding Member's listing row, which shares the Sandbox's id.
        let founder = sandbox_id.as_str();
        // One atomic statement against the row task creation wrote. `prev`
        // captures the pre-image under a row lock, so `changed` reflects
        // only the desired-state/stop-reason/retention delta; the marker
        // is always overwritten. Now in a transaction, since the listing
        // record below must commit with it, or the sidebar stops updating.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| StoreError::with_source("begin intent transaction", e))?;

        // A moved desired state means a pod going away or coming up new, and
        // each Member's command registry lived in the old pod's memory. Ahead
        // of the `sandboxes` lock, deliberately: `delete_task` cascades these
        // rows before it takes that lock. The lifecycle lock serializes intent
        // writes per Sandbox, so the unlocked read below cannot go stale.
        let cleared: Vec<String> = sqlx::query_scalar(
            r#"UPDATE task_running_commands r SET running = 0, updated_at = NOW()
                 FROM tasks t, sandboxes s
                WHERE t.task_id = r.task_id
                  AND t.sandbox_id = $1
                  AND s.sandbox_id = $1
                  AND s.desired_state IS DISTINCT FROM $2
                  AND r.running <> 0
            RETURNING r.task_id"#,
        )
        .bind(sandbox_id)
        .bind(write.desired_state.as_str())
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| StoreError::with_source("clear members' running commands", e))?;

        let changed: Option<bool> = sqlx::query_scalar(
            r#"WITH prev AS (
                   SELECT desired_state, stop_reason, archive_retention
                   FROM sandboxes
                   WHERE sandbox_id = $1
                   FOR UPDATE
               ),
               write AS (
                   UPDATE sandboxes s SET
                       desired_state = $2,
                       stop_reason = $3,
                       archive_retention = $4,
                       operation_kind = $5,
                       operation_generation = $6,
                       operation_started_at = $7,
                       started_at = CASE WHEN $8 THEN NOW() ELSE s.started_at END,
                       desired_state_updated_at = NOW(),
                       updated_at = NOW(),
                       -- A start provisions a fresh volume, so the reclaim mark
                       -- is stale the moment intent moves toward Running.
                       storage_reclaimed_at =
                           CASE WHEN $8 THEN NULL ELSE s.storage_reclaimed_at END
                   -- Reading `prev` here makes it run before this update;
                   -- without it, `prev` can read the row afterwards and every
                   -- write counts as changed.
                   WHERE s.sandbox_id = $1 AND EXISTS (SELECT 1 FROM prev)
                   RETURNING 1
               )
               SELECT
                   (SELECT desired_state FROM prev) IS DISTINCT FROM $2
                   OR (SELECT stop_reason FROM prev) IS DISTINCT FROM $3
                   OR (SELECT archive_retention FROM prev) IS DISTINCT FROM $4
               FROM write"#,
        )
        .bind(sandbox_id)
        .bind(write.desired_state.as_str())
        .bind(write.stop_reason.map(SandboxStopReason::as_str))
        .bind(write.retention.map(ArchiveRetention::as_str))
        .bind(write.marker.kind.as_str())
        .bind(write.marker.generation.value())
        .bind(write.marker.started_at)
        // Lifecycle owns the start timestamp: bump it whenever intent moves
        // toward Running (start/restart/redeploy), regardless of caller path.
        .bind(write.desired_state == SandboxDesiredState::Running)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| StoreError::with_source("persist lifecycle intent", e))?;

        // The pod that reported is going away, except on a start, which may
        // find it already running and would hide a warning it still has.
        if write.marker.kind != OperationKind::Start {
            sqlx::query!(
                "DELETE FROM sandbox_pressure WHERE sandbox_id = $1",
                sandbox_id.as_str()
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| StoreError::with_source("clear sandbox pressure", e))?;
        }

        // Only when intent actually moved: the marker is rewritten on every
        // operation, and `changed` is the axis that reaches the session status,
        // which the conversation shows too. Last, per the lock order in
        // `moatless_core::change_feed`.
        let mut moved: Vec<&str> = cleared.iter().map(String::as_str).collect();
        if changed == Some(true) && !moved.contains(&founder) {
            moved.push(founder);
        }
        record_changes(&mut tx, &moved, "intent").await?;
        tx.commit()
            .await
            .map_err(|e| StoreError::with_source("commit intent transaction", e))?;

        match changed {
            Some(true) => Ok(IntentEffect::Changed),
            Some(false) => Ok(IntentEffect::Unchanged),
            None => Err(StoreError::new(format!(
                "sandbox {sandbox_id} has no row persisting intent"
            ))),
        }
    }

    async fn commit_fact_and_clear_marker(
        &self,
        sandbox_id: &SandboxId,
        task_id: &TaskId,
        event: &LifecycleEvent,
    ) -> Result<(), StoreError> {
        let payload = serde_json::to_value(event.payload())
            .map_err(|e| StoreError::with_source("serialize completion payload", e))?;

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| StoreError::with_source("begin completion transaction", e))?;

        // Persist the deterministic completion fact. ON CONFLICT keeps the commit
        // idempotent across at-least-once retries of the same generation.
        sqlx::query(
            r#"INSERT INTO task_events (
                   event_id, task_id, type, sub_type, is_error,
                   agent_profile, turn_number, payload, timestamp
               ) VALUES ($1, $2, 'sandbox', $3, $4, NULL, NULL, $5, $6)
               ON CONFLICT (event_id) DO NOTHING"#,
        )
        .bind(&event.event_id)
        .bind(task_id)
        .bind(event.sub_type())
        .bind(event.is_error())
        .bind(&payload)
        .bind(Utc::now().to_rfc3339())
        .execute(&mut *tx)
        .await
        .map_err(|e| StoreError::with_source("persist completion fact", e))?;

        // Before the marker clears, which is what makes a retry, or a stop a
        // newer start superseded, revoke nothing: the running pod's token is
        // at the current generation.
        if matches!(event.fact, EventFact::Stopped | EventFact::Removed) {
            sqlx::query!(
                r#"UPDATE sandboxes
                      SET token_generation = token_generation + 1,
                          previous_tokens_until = NOW() + make_interval(secs => $3)
                    WHERE sandbox_id = $1 AND operation_generation = $2"#,
                sandbox_id.as_str(),
                event.generation.value(),
                f64::from(STOPPED_TOKEN_DRAIN_SECS),
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| StoreError::with_source("revoke a stopped sandbox's tokens", e))?;
        }

        // Clear the marker in the same transaction: the fact is durable and the
        // operation is acknowledged together.
        clear_marker_on(&mut *tx, sandbox_id, event.generation)
            .await
            .map_err(|e| StoreError::with_source("clear marker on completion", e))?;

        tx.commit()
            .await
            .map_err(|e| StoreError::with_source("commit completion transaction", e))
    }

    async fn clear_marker(
        &self,
        sandbox_id: &SandboxId,
        generation: OperationGeneration,
    ) -> Result<(), StoreError> {
        clear_marker_on(&self.pool, sandbox_id, generation)
            .await
            .map_err(|e| StoreError::with_source("clear marker", e))?;
        Ok(())
    }

    async fn stopped_with_storage(
        &self,
        task_ids: &[String],
    ) -> Result<Vec<(String, DateTime<Utc>)>, StoreError> {
        if task_ids.is_empty() {
            return Ok(Vec::new());
        }
        // Inner join on `sandboxes`, so a Task that never had a Sandbox row is
        // absent rather than reading as converged Stopped the way `load` does:
        // here the question is which storage exists, not what is desired.
        // Backed by `sandboxes_reclaimable_idx`.
        sqlx::query_as(
            r#"SELECT t.task_id, s.desired_state_updated_at
               FROM tasks t
               JOIN sandboxes s ON s.sandbox_id = t.sandbox_id
               WHERE t.task_id = ANY($1)
                 AND desired_state = 'stopped'
                 AND storage_reclaimed_at IS NULL"#,
        )
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("load stopped sandboxes with storage", e))
    }

    async fn mark_storage_reclaimed(&self, sandbox_id: &SandboxId) -> Result<(), StoreError> {
        sqlx::query(
            r#"UPDATE sandboxes SET storage_reclaimed_at = NOW(), updated_at = NOW()
               WHERE sandbox_id = $1"#,
        )
        .bind(sandbox_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| StoreError::with_source("mark storage reclaimed", e))
    }

    async fn set_resource_override(
        &self,
        sandbox_id: &SandboxId,
        resource_override: Option<&ResourceOverride>,
    ) -> Result<(), StoreError> {
        sqlx::query("UPDATE sandboxes SET resource_override = $2 WHERE sandbox_id = $1")
            .bind(sandbox_id)
            .bind(resource_override.map(sqlx::types::Json))
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(|e| StoreError::with_source("record sandbox resource override", e))
    }

    async fn record_running_commands(&self, task_id: &str, running: i32) -> Result<(), StoreError> {
        // In a transaction for the reason `persist_intent` is: the listing
        // record has to commit with the row it describes, or the sidebar holds
        // a count nothing will tell it to re-read.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| StoreError::with_source("begin running-commands transaction", e))?;

        // No `sandboxes` lock, deliberately: `delete_task` deletes the `tasks`
        // row before it locks `sandboxes`, and this upsert's foreign key needs
        // that `tasks` row, so taking `sandboxes` first could deadlock it.
        let previous: i32 = sqlx::query_scalar(
            "SELECT running FROM task_running_commands WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| StoreError::with_source("lock running commands", e))?
        .unwrap_or(0);

        // From `tasks`, so a report for a deleted Task writes nothing.
        let written = sqlx::query(
            "INSERT INTO task_running_commands (task_id, running) \
             SELECT task_id, $2 FROM tasks WHERE task_id = $1 \
             ON CONFLICT (task_id) DO UPDATE SET running = EXCLUDED.running, updated_at = NOW()",
        )
        .bind(task_id)
        .bind(running)
        .execute(&mut *tx)
        .await
        .map_err(|e| StoreError::with_source("persist running commands", e))?
        .rows_affected()
            > 0;

        if written && (previous > 0) != (running > 0) {
            record_changes(&mut tx, &[task_id], "commands").await?;
        }

        tx.commit()
            .await
            .map_err(|e| StoreError::with_source("commit running-commands transaction", e))
    }

    async fn record_unreported_commands(
        &self,
        task_id: &str,
        commands: &[OutstandingCommand],
        revision: i64,
    ) -> Result<(), StoreError> {
        let payload = serde_json::to_value(commands)
            .map_err(|e| StoreError::with_source("encode the unreported commands", e))?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| StoreError::with_source("begin unreported-commands transaction", e))?;

        let previous: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT commands FROM sandbox_unreported_commands WHERE task_id = $1 FOR UPDATE",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| StoreError::with_source("lock the unreported commands", e))?;

        // The revision predicate makes a late write harmless: the pod
        // writes off its registry lock, so an older, larger set can land
        // after a newer one and resurrect a command already told to the
        // agent. Strict `<`: a resent revision is a no-op, not a rewrite.
        let applied = sqlx::query(
            r#"INSERT INTO sandbox_unreported_commands (task_id, commands, revision)
               VALUES ($1, $2, $3)
               ON CONFLICT (task_id) DO UPDATE SET
                   commands = EXCLUDED.commands,
                   revision = EXCLUDED.revision,
                   updated_at = NOW()
               WHERE sandbox_unreported_commands.revision < EXCLUDED.revision"#,
        )
        .bind(task_id)
        .bind(&payload)
        .bind(revision)
        .execute(&mut *tx)
        .await
        .map_err(|e| StoreError::with_source("persist the unreported commands", e))?
        .rows_affected()
            > 0;

        // The listing names each running command, and
        // `record_running_commands` wakes clients only when the count crosses
        // zero, so a changed set is announced here.
        let before = previous
            .and_then(|stored| serde_json::from_value::<Vec<OutstandingCommand>>(stored).ok())
            .unwrap_or_default();
        if applied && running_labels(&before) != running_labels(commands) {
            record_changes(&mut tx, &[task_id], "commands").await?;
        }
        tx.commit()
            .await
            .map_err(|e| StoreError::with_source("commit unreported-commands transaction", e))
    }

    async fn record_pressure(
        &self,
        task_id: &str,
        pressure: &SandboxPressure,
    ) -> Result<(), StoreError> {
        // The founding Task's id is the Sandbox's id, and still names it once
        // that Task is deleted and other Members remain.
        if pressure.is_calm() {
            return sqlx::query!(
                r#"DELETE FROM sandbox_pressure
                   WHERE sandbox_id =
                         COALESCE((SELECT t.sandbox_id FROM tasks t WHERE t.task_id = $1), $1)"#,
                task_id,
            )
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(|e| StoreError::with_source("clear sandbox pressure", e));
        }
        let (memory, disk) = (pressure.memory.as_ref(), pressure.disk.as_ref());
        // From `sandboxes` at `running`, so a report that lands after a stop
        // does not bring back the warning the stop cleared.
        sqlx::query!(
            r#"INSERT INTO sandbox_pressure (
                   sandbox_id, memory_since, memory_used_bytes, memory_limit_bytes,
                   oom_killed_at, disk_since, disk_used_bytes, disk_limit_bytes)
               SELECT s.sandbox_id, $2, $3, $4, $5, $6, $7, $8
               FROM sandboxes s
               WHERE s.sandbox_id =
                     COALESCE((SELECT t.sandbox_id FROM tasks t WHERE t.task_id = $1), $1)
                 AND s.desired_state = $9
               ON CONFLICT (sandbox_id) DO UPDATE SET
                   memory_since = EXCLUDED.memory_since,
                   memory_used_bytes = EXCLUDED.memory_used_bytes,
                   memory_limit_bytes = EXCLUDED.memory_limit_bytes,
                   oom_killed_at = EXCLUDED.oom_killed_at,
                   disk_since = EXCLUDED.disk_since,
                   disk_used_bytes = EXCLUDED.disk_used_bytes,
                   disk_limit_bytes = EXCLUDED.disk_limit_bytes,
                   reported_at = NOW()"#,
            task_id,
            memory.map(|m| m.since),
            memory.map(|m| m.used_bytes),
            memory.map(|m| m.limit_bytes),
            pressure.oom_killed_at,
            disk.map(|d| d.since),
            disk.map(|d| d.used_bytes),
            disk.map(|d| d.limit_bytes),
            SandboxDesiredState::Running.as_str(),
        )
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| StoreError::with_source("persist sandbox pressure", e))
    }

    async fn take_unreported_commands(
        &self,
        task_id: &str,
    ) -> Result<Vec<OutstandingCommand>, StoreError> {
        // Read and clear in one statement, so two racing starts can't both
        // announce the same loss. `revision` is deliberately left as-is: a
        // write from the dying pod can still land after this, and resetting
        // it would resurrect what the agent's already been shown. The
        // replacement seeds its own counter from the clock, outrunning it.
        let stored: Option<serde_json::Value> = sqlx::query_scalar(
            r#"WITH prev AS (
                   SELECT task_id, commands
                   FROM sandbox_unreported_commands
                   WHERE task_id = $1
                   FOR UPDATE
               )
               UPDATE sandbox_unreported_commands d SET
                   commands = '[]'::jsonb,
                   updated_at = NOW()
               FROM prev
               WHERE d.task_id = prev.task_id
               RETURNING prev.commands"#,
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("take the unreported commands", e))?;

        let Some(stored) = stored else {
            return Ok(Vec::new());
        };
        serde_json::from_value(stored)
            .map_err(|e| StoreError::with_source("decode the unreported commands", e))
    }

    async fn bump_token_generation(
        &self,
        sandbox_id: &str,
    ) -> Result<Option<(i64, Option<String>)>, StoreError> {
        sqlx::query_as(
            r#"UPDATE sandboxes
                  SET token_generation = token_generation + 1,
                      previous_tokens_until = NULL,
                      updated_at = NOW()
                WHERE sandbox_id = $1
            RETURNING token_generation, COALESCE(driver_user_id, owner_user_id)"#,
        )
        .bind(sandbox_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("bump token generation", e))
    }

    async fn switch_driver(
        &self,
        sandbox_id: &str,
        user_id: Option<&str>,
    ) -> Result<Option<DriverChange>, StoreError> {
        // `FOR UPDATE` serializes two switches: the later one re-reads the
        // row the earlier committed, so a repeat of the same driver is no
        // change and bumps nothing.
        sqlx::query_as(
            r#"WITH previous AS (
                   SELECT sandbox_id, owner_user_id,
                          COALESCE(driver_user_id, owner_user_id) AS previous_user_id
                     FROM sandboxes
                    WHERE sandbox_id = $1
                      FOR UPDATE
               )
               UPDATE sandboxes s
                  SET driver_user_id = $2,
                      token_generation = s.token_generation + 1,
                      previous_tokens_until = NULL,
                      updated_at = NOW()
                 FROM previous p
                WHERE s.sandbox_id = p.sandbox_id
                  AND p.previous_user_id IS DISTINCT FROM COALESCE($2::text, p.owner_user_id)
            RETURNING s.token_generation AS generation, p.previous_user_id,
                      COALESCE(s.driver_user_id, s.owner_user_id) AS user_id"#,
        )
        .bind(sandbox_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| StoreError::with_source("switch the sandbox driver", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts() -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000, 0)
            .single()
            .expect("valid ts")
    }

    #[test]
    fn marker_reconstructs_only_when_all_columns_present() {
        let full = marker_from_columns(Some("stop".to_string()), Some(7), Some(ts()));
        let marker = full.expect("full marker");
        assert_eq!(marker.kind, OperationKind::Stop);
        assert_eq!(marker.generation, OperationGeneration(7));

        // A partial marker (any column NULL) is no marker.
        assert!(marker_from_columns(None, Some(7), Some(ts())).is_none());
        assert!(marker_from_columns(Some("stop".to_string()), None, Some(ts())).is_none());
        assert!(marker_from_columns(Some("stop".to_string()), Some(7), None).is_none());
        // An unknown kind slug is not a valid marker.
        assert!(marker_from_columns(Some("bogus".to_string()), Some(7), Some(ts())).is_none());
    }

    #[test]
    fn a_pin_counts_even_when_it_names_the_owner() {
        let shape = |run_as: &str, pinned| SandboxShape {
            workspace_id: "ws".to_string(),
            owner_user_id: Some("owner".to_string()),
            run_as_user_id: Some(run_as.to_string()),
            run_as_pinned: pinned,
            driver_user_id: Some("visitor".to_string()),
            reporter_user_id: None,
            public: true,
            loop_opened: false,
            branch: None,
            headless: false,
            agent_profile: None,
            use_tmux: false,
            node_selector: None,
            stop_when_done: false,
            token_generation: 1,
            previous_tokens_until: None,
            resource_override: None,
        };
        assert_eq!(shape("owner", false).pinned_run_as(), None);
        assert_eq!(shape("owner", true).pinned_run_as(), Some("owner"));
        assert_eq!(shape("bot", false).pinned_run_as(), Some("bot"));
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_db_tests.rs"]
mod db_tests;
