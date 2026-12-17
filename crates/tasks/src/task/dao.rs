//! Task DAO — queries for task data access.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::AssertSqlSafe;

use super::group::{GroupChange, GroupExpectation, TaskGroup};
use super::group_dao;
use super::models::{
    CheckoutMode, SandboxIntentView, SandboxPlacement, Task, TaskFilter, TaskPatch, TaskStatus,
    Visibility,
};
use super::pin_dao::{self, OrderSlot};
use super::read_receipt_dao;
use super::settle_dao;
use super::snooze_dao;
use moatless_core::db::DbPool;
use moatless_identity::secret::task_secrets::{TaskSecretRemoval, remove_task_secrets};
use moatless_types::access_control::{ScopeContext, ScopedEntity};
use moatless_types::agent::{AgentProfile, AgentProperties};
use moatless_types::task::{TaskRelationType, TurnStatus};

/// DAO trait for task persistence. The generated mock inherits this trait's
/// visibility; `test-support` gates it since
/// [`super::test_support::ScriptedTasks`] uses the mock in a host test.
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
#[async_trait]
pub(crate) trait TaskDao: Send + Sync {
    /// Find by `task_id`, scoped to access control.
    async fn find_by_id(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Task>, sqlx::Error>;
    /// The status of the Task [`Self::find_by_id`] would return, without
    /// reading the rest of the row.
    async fn find_readable_status(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<TaskStatus>, sqlx::Error>;
    /// Find by `task_id`, scoped to the `write_filter` rule.
    async fn find_written_by_id(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Task>, sqlx::Error>;
    /// See [`super::stored_access_dao::of_task`].
    async fn stored_access(&self, task_id: &str) -> Result<Option<serde_json::Value>, sqlx::Error>;
    /// See [`moatless_ports::task::TaskReader::sandbox_members`].
    async fn sandbox_members(&self, sandbox: &str, tree: bool) -> Result<Vec<String>, sqlx::Error>;
    /// See [`PgTaskDao::created_sandbox`].
    async fn created_sandbox(&self, task_id: &str, sandbox: &str) -> Result<bool, sqlx::Error>;
    /// Find by `task_id`, scoped to the `owner_filter` rule.
    async fn find_owned_by_id(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Task>, sqlx::Error>;
    /// Insert a task, with its compiled `access` in the same transaction.
    /// `row.workspace_id` must be set: every Task runs in a Workspace, and the
    /// Sandbox row written alongside it is keyed on that id.
    async fn insert_task(
        &self,
        row: &Task,
        placement: &SandboxPlacement,
        access: Option<super::access::NewAccess>,
    ) -> Result<(), sqlx::Error>;
    /// Undo an `insert_task` whose creation then failed: removes the
    /// just-created Task and its rows, never the Sandbox row — it belongs to
    /// the members the Task tried to join.
    async fn delete_inserted_task(&self, task_id: &str) -> Result<bool, sqlx::Error>;
    /// Free the id of a Task that errored before anything was said, reporting
    /// whether one existed. The `Error`/no-messages/`ctx`-owned check runs
    /// atomically in `WHERE`; deletes all rows under the id.
    async fn delete_errored_empty_task(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error>;
    async fn list_tasks(&self, filter: &TaskFilter) -> Result<(Vec<Task>, i64), sqlx::Error>;
    /// Update task fields for the caller's scope, one statement per field, each
    /// embedding `write_filter`, or `owner_filter` for a
    /// [`TaskPatch::owner_only`] patch. An empty `patch` returns `Ok(true)` with no writes
    /// — the caller already read-checked.
    async fn update_task(
        &self,
        task_id: &str,
        patch: &TaskPatch,
        ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error>;
    /// Name `task_id` unless it already has a non-blank name; `false` when it
    /// had one or does not exist. Unscoped: only a system writer calls it.
    async fn name_if_unnamed(&self, task_id: &str, name: &str) -> Result<bool, sqlx::Error>;
    /// Recompute `tasks.total_cost_usd` as the sum of every turn's priced cost,
    /// from durable `task_turns.metrics` rows — idempotent, since a redelivered
    /// event yields the same sum, unlike an increment.
    async fn recompute_total_cost(&self, task_id: &str) -> Result<(), sqlx::Error>;
    /// Flip status to `new_status` unless already `Closed`, atomically via
    /// `WHERE status <> 'closed'` so no racing event resurrects a `Closed`
    /// task. System callers pass `ScopeContext::system()`.
    async fn update_status_if_not_closed(
        &self,
        task_id: &str,
        new_status: TaskStatus,
        ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error>;
    /// Delete a task. Returns `true` when a row was deleted, `false` when the
    /// task was not found or the caller does not own it (existence hiding).
    async fn delete_task(&self, task_id: &str, ctx: &ScopeContext) -> Result<bool, sqlx::Error>;

    /// Claim an unused Task for deletion; inherited conversation does not count as use.
    async fn close_if_unused(&self, task_id: &str, ctx: &ScopeContext)
    -> Result<bool, sqlx::Error>;

    /// Side chats owned by this parent, including closed ones.
    async fn side_chat_ids(&self, task_id: &str) -> Result<Vec<String>, sqlx::Error>;
    async fn exists_by_short_id(&self, short_id: &str) -> Result<bool, sqlx::Error>;
    async fn get_created_times(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error>;
    async fn get_sandbox_started_times(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error>;
    /// Batch-fetch the durable Sandbox lifecycle state (desired state, stop
    /// reason, timestamps) from `sandboxes`. A Task with no Sandbox row gets
    /// the lazy converged-Stopped default.
    async fn get_sandbox_intents(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, SandboxIntentView>, sqlx::Error>;
    /// Batch-fetch `ttl_minutes` for the given tasks. Tasks with no row are
    /// omitted (not present in the map).
    async fn get_ttl_minutes_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error>;
    /// Batch-fetch `close_after_settled_days` for the given tasks. Tasks with no row
    /// are omitted (not present in the map).
    async fn get_close_after_settled_days_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error>;
    /// Batch-fetch `settle_after_hours` for the given tasks. Like
    /// `get_cold_after_hours_map`, an absent entry means "deployment default".
    async fn get_settle_after_hours_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error>;
    /// When each of the given tasks became settled, for those that are: every
    /// follower has settled it, or nobody follows it and the reaper settled it.
    /// The latest settle time of the task and its followers wins.
    async fn get_settled_since_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error>;
    /// Whether `user_id` follows `task_id` and has it settled now.
    async fn is_settled_for(&self, user_id: &str, task_id: &str) -> Result<bool, sqlx::Error>;
    /// Settle `task_id` for every follower who has not pinned it, unsettled it
    /// by hand, opted it out, or had it asleep since `idle_since`, and stamp
    /// the task's own `auto_settled_at`. Returns whether any row moved.
    async fn auto_settle_task(
        &self,
        task_id: &str,
        at: DateTime<Utc>,
        idle_since: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error>;
    /// Batch-fetch `cold_after_hours` for the given tasks. The column is
    /// nullable and tasks that leave it unset are omitted, so an absent entry
    /// and a `NULL` both mean "follow the deployment default".
    async fn get_cold_after_hours_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error>;
    /// List task IDs of all tasks currently in `status = 'open'`.
    async fn list_open_task_ids(&self) -> Result<Vec<String>, sqlx::Error>;

    /// List `(task_id, sandbox_id)` for every active member of the given
    /// sandboxes. A member is a task attached to the sandbox, including the one
    /// whose id names it, so a sandbox with no fork returns one pair.
    async fn list_sandbox_members(
        &self,
        sandbox_ids: &[String],
    ) -> Result<Vec<(String, String)>, sqlx::Error>;

    /// The Sandbox to stop now that `task_id`'s agent run has finished, when it
    /// asked to be stopped that way (`sandboxes.stop_when_done`) and nothing
    /// else is still using it.
    ///
    /// `None` on every other shape — still busy, or a turn owed — leaves the
    /// pod to the idle reaper, the only other thing that stops it.
    async fn sandbox_to_stop_when_done(&self, task_id: &str)
    -> Result<Option<String>, sqlx::Error>;

    /// Upsert a user's read marker for a task. Monotonic — never moves the
    /// stored `last_read_at` backwards, so out-of-order calls are safe.
    async fn mark_task_read(
        &self,
        user_id: &str,
        task_id: &str,
        read_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error>;

    /// Rewind a user's read marker to just before `task_id`'s latest turn
    /// ended, so that turn reads as unseen; removes the marker when no turn
    /// has ended.
    async fn mark_task_unread(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error>;

    /// Batch-fetch a user's `last_read_at` for the given tasks. Tasks the user
    /// has never opened are omitted (not present in the map).
    async fn get_read_receipts(
        &self,
        user_id: &str,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error>;

    /// Make `user_id` follow `task_id`. Idempotent — following an
    /// already-followed task is a no-op.
    async fn follow_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error>;

    /// Make `user_id` stop following `task_id`. Idempotent — unfollowing a task
    /// that isn't followed is a no-op.
    async fn unfollow_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error>;

    async fn settle_task(
        &self,
        user_id: &str,
        task_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error>;

    async fn unsettle_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error>;

    /// Let the reaper auto-settle `task_id` for `user_id` again, or opt it out
    /// from `at`. Settles or unsettles nothing itself.
    async fn set_auto_settle(
        &self,
        user_id: &str,
        task_id: &str,
        enabled: bool,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error>;

    async fn snooze_task(
        &self,
        user_id: &str,
        task_id: &str,
        until: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error>;

    /// Clear the snooze, stamping `snooze_woke_at` with when it woke: `at`, or
    /// its own timer when that ran out first.
    async fn unsnooze_task(
        &self,
        user_id: &str,
        task_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error>;

    /// Pin `task_id` in `user_id`'s listing. Pinning promotes: it also
    /// un-settles the Task and clears its snooze. `order_key` is taken only
    /// by a fresh pin, so a repeated pin keeps the slot the user arranged.
    async fn pin_task(
        &self,
        user_id: &str,
        task_id: &str,
        order_key: Option<String>,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error>;

    /// Unpin, dropping the pinned slot with the pin.
    async fn unpin_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error>;

    /// Put `task_id` in `group`, or ungroup it with `None`, on `user_id`'s
    /// follow, unless its group is no longer the one `expected` names.
    async fn set_task_group(
        &self,
        user_id: &str,
        task_id: &str,
        group: Option<TaskGroup>,
        expected: GroupExpectation,
    ) -> Result<GroupChange, sqlx::Error>;

    /// Put `task_id` in `parent_task_id`'s group on `user_id`'s follows, or in
    /// a new one named after the parent that the parent joins too. `None` when
    /// the setting is off, either follow is missing, or the Task is grouped.
    async fn group_with_parent(
        &self,
        user_id: &str,
        task_id: &str,
        parent_task_id: &str,
    ) -> Result<Option<TaskGroup>, sqlx::Error>;

    /// Set the fractional-index key `user_id`'s `slot` block sorts by.
    async fn set_order_key(
        &self,
        user_id: &str,
        task_id: &str,
        slot: OrderSlot,
        order_key: &str,
    ) -> Result<(), sqlx::Error>;

    async fn clear_snoozed_for_follower(
        &self,
        user_id: &str,
        task_id: &str,
    ) -> Result<(), sqlx::Error>;

    /// Batch-fetch the subset of `task_ids` that `user_id` currently follows.
    async fn get_followed(
        &self,
        user_id: &str,
        task_ids: &[String],
    ) -> Result<std::collections::HashSet<String>, sqlx::Error>;
}

/// PostgreSQL implementation of [`TaskDao`].
pub(crate) struct PgTaskDao {
    pub(super) pool: DbPool,
}

impl PgTaskDao {
    pub(crate) fn new(pool: DbPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl TaskDao for PgTaskDao {
    async fn find_by_id(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Task>, sqlx::Error> {
        let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "", 2);
        self.find_under(task_id, ctx, &access).await
    }

    async fn find_readable_status(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<TaskStatus>, sqlx::Error> {
        self.status_under(task_id, ctx).await
    }

    async fn find_written_by_id(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Task>, sqlx::Error> {
        let write = moatless_core::db::access_control::write_filter(ScopedEntity::Task, "", 2);
        self.find_under(task_id, ctx, &write).await
    }

    async fn stored_access(&self, task_id: &str) -> Result<Option<serde_json::Value>, sqlx::Error> {
        super::stored_access_dao::of_task(&self.pool, task_id).await
    }

    async fn sandbox_members(&self, sandbox: &str, tree: bool) -> Result<Vec<String>, sqlx::Error> {
        self.members_of(sandbox, tree).await
    }

    async fn created_sandbox(&self, task_id: &str, sandbox: &str) -> Result<bool, sqlx::Error> {
        self.ancestor_of(task_id, sandbox).await
    }

    async fn find_owned_by_id(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<Task>, sqlx::Error> {
        let owner = moatless_core::db::access_control::owner_filter(ScopedEntity::Task, "", 2);
        self.find_under(task_id, ctx, &owner).await
    }

    async fn insert_task(
        &self,
        row: &Task,
        placement: &SandboxPlacement,
        access: Option<super::access::NewAccess>,
    ) -> Result<(), sqlx::Error> {
        // The column is nullable for rows written before workspaces existed, so
        // the invariant is enforced here rather than by the schema.
        let workspace_id = row.workspace_id.clone().ok_or_else(|| {
            sqlx::Error::Protocol(format!(
                "task {} has no workspace_id; every task is created in a workspace",
                row.task_id
            ))
        })?;

        let mut tx = self.pool.begin().await?;

        // Task controls Sandbox: naming no sandbox writes the Sandbox row
        // here in the same transaction as the Task; naming one joins the
        // existing Sandbox instead. `run_as_user_id` follows `Actor::run_as`
        // (Task > Workspace account > work owner). `storage_reclaimed_at` is
        // stamped since a never-started Sandbox owns no volume.
        let sandbox_id = row.sandbox_id().to_string();
        if row.sandbox_id.is_none() {
            let owner = row.owner_user_id.as_deref().or(row.created_by.as_deref());
            sqlx::query(
                r#"INSERT INTO sandboxes (
                       sandbox_id, workspace_id, owner_user_id, run_as_user_id,
                       branch, headless, agent_profile, use_tmux, storage_reclaimed_at,
                       node_selector, stop_when_done
                   )
                   VALUES ($1, $7, $2,
                          COALESCE(NULLIF($8, ''), NULLIF($11, ''), $2),
                          $3, $4, $5, $6, NOW(), $9, $10)"#,
            )
            .bind(&sandbox_id)
            .bind(owner)
            .bind(&row.branch)
            .bind(row.headless)
            .bind(row.agent_profile.as_str())
            // The catalog is the authority for which harness runs over tmux, and
            // it lives in this band. The control plane reads the answer.
            .bind(crate::agent::catalog::use_tmux_for(row.agent_profile))
            .bind(&workspace_id)
            .bind(&row.run_as_user_id)
            .bind(placement.node_selector.as_ref().map(sqlx::types::Json))
            .bind(placement.stop_when_done)
            .bind(&placement.workspace_run_as_user_id)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            r#"INSERT INTO tasks (
                task_id, short_id, created_at, last_message_at, agent_profile,
                repository_id, status, total_cost_usd, template_id,
                name, description, branch,
                created_by, visibility, owner_user_id, run_as_user_id,
                append_system_prompt, updated_at, headless, ttl_minutes,
                close_after_settled_days, loop_id, model,
                workspace_id, sandbox_id, checkout_mode, skills, memory_preload,
                settle_after_hours, reporter_user_id, agent_properties
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                $11, $12, $13, $14, $15, $16, $17,
                NOW(), $18, $19, $20, $21, $22,
                $23, $24, $25, $26, $27, $28, $29, $30
            )"#,
        )
        .bind(&row.task_id)
        .bind(&row.short_id)
        .bind(row.created_at.to_rfc3339())
        .bind(row.last_message_at.to_rfc3339())
        .bind(row.agent_profile.as_str())
        .bind(&row.repository_id)
        .bind(row.status.as_str())
        .bind(row.total_cost_usd)
        .bind(&row.template_id)
        .bind(&row.name)
        .bind(&row.description)
        .bind(&row.branch)
        .bind(&row.created_by)
        .bind(row.visibility.as_str())
        .bind(&row.owner_user_id)
        .bind(&row.run_as_user_id)
        .bind(&row.append_system_prompt)
        .bind(row.headless)
        .bind(row.ttl_minutes)
        .bind(row.close_after_settled_days)
        .bind(&row.loop_id)
        .bind(&row.model)
        .bind(&workspace_id)
        .bind(&sandbox_id)
        .bind(row.checkout_mode.map(CheckoutMode::as_str))
        .bind(&row.skills)
        .bind(&row.memory_preload)
        .bind(row.settle_after_hours)
        .bind(&row.reporter_user_id)
        .bind(sqlx::types::Json(&row.agent_properties))
        .execute(&mut *tx)
        .await?;
        if let Some(access) = &access {
            super::stored_access_dao::store_access(&mut *tx, &row.task_id, access).await?;
        }

        // A conversation coming into existence is a listing change. Last, after
        // the `tasks` insert — `record_change`'s "call this last".
        moatless_core::change_feed::listing::record_change(&mut tx, &row.task_id).await?;
        tx.commit().await?;

        // Loop attribution does not imply interest in a personal feed.
        // Deliberately after commit: a failed follow must not abort creation.
        if let Some(creator) = row.created_by.as_ref().filter(|_| row.loop_id.is_none())
            && let Err(e) = self.follow_task(creator, &row.task_id).await
        {
            tracing::warn!(
                error = %e,
                task_id = %row.task_id,
                "Failed to auto-follow task for creator"
            );
        }

        Ok(())
    }

    async fn delete_inserted_task(&self, task_id: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM task_tags WHERE task_id = $1")
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_follows WHERE task_id = $1")
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_read_receipts WHERE task_id = $1")
            .bind(task_id)
            .execute(&mut *tx)
            .await?;

        let parents = super::relations_dao::parent_ids(&mut tx, task_id).await?;
        let deleted: Option<String> =
            sqlx::query_scalar("DELETE FROM tasks WHERE task_id = $1 RETURNING task_id")
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?;
        let did_delete = deleted.is_some();
        if did_delete {
            crate::conversation::dao::delete_task(&mut tx, task_id).await?;
            super::removal_dao::record_deletion(&mut tx, task_id, &parents).await?;
        }
        tx.commit().await?;
        Ok(did_delete)
    }

    async fn delete_errored_empty_task(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error> {
        moatless_core::clearance::log_unreached(ctx, "task_write", &[task_id]);
        // `status`, the empty conversation and the owner rule are all in this
        // one `WHERE`, so a Task that became usable between the caller's read
        // and this call is not deleted by a decision that has gone stale.
        let ctrl = moatless_core::db::access_control::owner_filter(ScopedEntity::Task, "", 2);
        let sql = format!(
            "DELETE FROM tasks \
             WHERE task_id = $1 AND status = $5 AND {} \
               AND NOT EXISTS (SELECT 1 FROM conversation_messages WHERE task_id = $1) \
             RETURNING task_id, sandbox_id",
            ctrl.sql()
        );
        let mut tx = self.pool.begin().await?;
        let parents = super::relations_dao::parent_ids(&mut tx, task_id).await?;
        let deleted: Option<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(task_id)
            .bind(ctx.is_admin)
            .bind(&ctx.user_id)
            .bind(ctx.clearance.enforced_reach())
            .bind(TaskStatus::Error.as_str())
            .fetch_optional(&mut *tx)
            .await?;
        let Some((deleted_task_id, sandbox_id)) = deleted else {
            tx.commit().await?;
            return Ok(false);
        };

        // The Sandbox this Task was created with — never one it joined, since a
        // join failure deletes the Task instead of leaving it errored. Guarded
        // by the same last-member rule as `delete_task` anyway, so a shared
        // Sandbox reached by some other route keeps its row.
        if let Some(sandbox_id) = sandbox_id {
            let sandbox_exists: Option<String> = sqlx::query_scalar(
                "SELECT sandbox_id FROM sandboxes WHERE sandbox_id = $1 FOR UPDATE",
            )
            .bind(&sandbox_id)
            .fetch_optional(&mut *tx)
            .await?;
            if sandbox_exists.is_some() {
                let has_remaining_members: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE sandbox_id = $1)")
                        .bind(&sandbox_id)
                        .fetch_one(&mut *tx)
                        .await?;
                if !has_remaining_members {
                    sqlx::query("DELETE FROM sandboxes WHERE sandbox_id = $1")
                        .bind(&sandbox_id)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }

        // The failed incarnation's trail. Its activities are the part that
        // would be visible: a preflight failure publishes a Sandbox error
        // event, which is projected as an activity, and the conversation the
        // retry opens is read from that table.
        crate::conversation::dao::delete_task(&mut tx, &deleted_task_id).await?;
        sqlx::query("DELETE FROM task_events WHERE task_id = $1")
            .bind(&deleted_task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_tags WHERE task_id = $1")
            .bind(&deleted_task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_follows WHERE task_id = $1")
            .bind(&deleted_task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_read_receipts WHERE task_id = $1")
            .bind(&deleted_task_id)
            .execute(&mut *tx)
            .await?;

        super::removal_dao::record_deletion(&mut tx, &deleted_task_id, &parents).await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> Result<(Vec<Task>, i64), sqlx::Error> {
        // One row of the joined result set: the total, plus the page columns.
        //
        // Every page column is optional because the query always emits the
        // total, even when the requested offset lies past the end of the
        // filtered relation — that case comes back as a single row whose page
        // columns are all NULL. See [`TaskPageRow::into_task`].
        #[derive(sqlx::FromRow)]
        struct TaskPageRow {
            total_count: i64,
            task_id: Option<String>,
            short_id: Option<String>,
            created_at: Option<String>,
            last_message_at: Option<String>,
            agent_profile: Option<String>,
            repository_id: Option<String>,
            workspace_id: Option<String>,
            sandbox_id: Option<String>,
            checkout_mode: Option<String>,
            status: Option<String>,
            total_cost_usd: Option<f64>,
            template_id: Option<String>,
            name: Option<String>,
            description: Option<String>,
            branch: Option<String>,
            model: Option<String>,
            created_by: Option<String>,
            reporter_user_id: Option<String>,
            visibility: Option<String>,
            owner_user_id: Option<String>,
            run_as_user_id: Option<String>,
            updated_at: Option<DateTime<Utc>>,
            append_system_prompt: Option<String>,
            headless: Option<bool>,
            ttl_minutes: Option<i32>,
            close_after_settled_days: Option<i32>,
            settle_after_hours: Option<i32>,
            loop_id: Option<String>,
            skills: Option<Vec<String>>,
            memory_preload: Option<Vec<String>>,
            agent_properties: Option<sqlx::types::Json<AgentProperties>>,
        }

        impl TaskPageRow {
            /// The total-only row the query emits when the page is empty, which
            /// carries the total but no task.
            fn is_total_only(&self) -> bool {
                self.task_id.is_none()
            }

            /// `None` only when a `NOT NULL` column came back NULL, or held an
            /// unnamed value. Callers must reject that, not skip the row —
            /// skipping would drift the page's tasks from its total.
            fn into_task(self) -> Option<Task> {
                fn timestamp(value: &str) -> Option<DateTime<Utc>> {
                    DateTime::parse_from_rfc3339(value)
                        .ok()
                        .map(|parsed| parsed.with_timezone(&Utc))
                }

                Some(Task {
                    task_id: self.task_id?,
                    short_id: self.short_id,
                    created_at: timestamp(&self.created_at?)?,
                    last_message_at: timestamp(&self.last_message_at?)?,
                    agent_profile: AgentProfile::parse(&self.agent_profile?)?,
                    repository_id: self.repository_id,
                    workspace_id: self.workspace_id,
                    sandbox_id: self.sandbox_id,
                    checkout_mode: self
                        .checkout_mode
                        .and_then(|v| CheckoutMode::try_from(v).ok()),
                    status: TaskStatus::try_from(self.status?.as_str()).ok()?,
                    total_cost_usd: self.total_cost_usd?,
                    template_id: self.template_id,
                    name: self.name,
                    description: self.description,
                    branch: self.branch,
                    model: self.model,
                    created_by: self.created_by,
                    reporter_user_id: self.reporter_user_id,
                    visibility: Visibility::try_from(self.visibility?.as_str()).ok()?,
                    owner_user_id: self.owner_user_id,
                    run_as_user_id: self.run_as_user_id,
                    updated_at: self.updated_at,
                    append_system_prompt: self.append_system_prompt,
                    headless: self.headless?,
                    ttl_minutes: self.ttl_minutes?,
                    close_after_settled_days: self.close_after_settled_days?,
                    settle_after_hours: self.settle_after_hours,
                    loop_id: self.loop_id,
                    // NOT NULL in `tasks`, so only the total-only row can be
                    // NULL here — and that row is rejected before this point.
                    skills: self.skills.unwrap_or_default(),
                    memory_preload: self.memory_preload.unwrap_or_default(),
                    agent_properties: self.agent_properties.map_or_default(|p| p.0),
                })
            }
        }

        let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "t.", 1);
        // `filtered` is the single source for page and total, so they can't
        // drift apart. `EXISTS` subqueries (not joins) keep tag/relation
        // filters from fanning a multi-tag task into several rows and
        // over-counting. `total LEFT JOIN page ON TRUE` keeps the total
        // available when an offset past the end leaves the page empty.
        let sql = format!(
            r#"WITH filtered AS (
                SELECT
                    t.task_id, t.short_id, t.created_at, t.last_message_at, t.agent_profile,
                    t.repository_id, t.workspace_id, t.status, t.total_cost_usd, t.template_id,
                    t.sandbox_id, t.checkout_mode,
                    t.name, t.description, t.branch,
                    t.model, t.created_by, t.reporter_user_id, t.visibility, t.owner_user_id,
                    t.run_as_user_id,
                    t.created_at_db, t.updated_at, t.append_system_prompt,
                    t.headless, t.ttl_minutes,
                    t.close_after_settled_days, t.settle_after_hours, t.loop_id, t.skills,
                    t.memory_preload, t.agent_properties
                FROM tasks t
                WHERE {}
                  AND ($5::text IS NULL OR t.status = $5)
                  AND ($12::text IS NULL OR t.status != $12)
                  AND ($6::text IS NULL OR t.repository_id = $6)
                  AND ($7::text IS NULL OR t.created_by = $7)
                  AND ($8::text IS NULL OR EXISTS (
                      SELECT 1 FROM task_tags tt
                      JOIN tags tg ON tg.tag_id = tt.tag_id
                      WHERE tt.task_id = t.task_id
                        AND tg.name = $8
                  ))
                  -- Both parent edges: a fork shows up under the Task it was
                  -- branched off, exactly as a child shows up under its creator.
                  AND ($9::text IS NULL OR EXISTS (
                      SELECT 1 FROM task_relations tr
                      WHERE tr.from_task_id = t.task_id
                        AND tr.relation_type = ANY($14)
                        AND tr.to_task_id = $9
                  ))
                  AND ($13::text IS NULL OR EXISTS (
                      SELECT 1 FROM task_follows tf
                      WHERE tf.task_id = t.task_id
                        AND tf.user_id = $13
                  ))
            ),
            total AS (SELECT COUNT(*) AS total_count FROM filtered),
            page AS (
                SELECT * FROM filtered
                ORDER BY updated_at DESC NULLS LAST
                LIMIT $10 OFFSET $11
            )
            SELECT tot.total_count, p.*
            FROM total tot
            LEFT JOIN page p ON TRUE
            ORDER BY p.updated_at DESC NULLS LAST"#,
            access.sql(),
        );
        let rows = sqlx::query_as::<_, TaskPageRow>(AssertSqlSafe(sql))
            .bind(filter.scope.is_admin)
            .bind(&filter.scope.user_id)
            .bind(filter.scope.clearance.enforced_reach())
            .bind(filter.scope.clearance.enforced_isolation())
            .bind(filter.status.map(TaskStatus::as_str))
            .bind(&filter.repository_id)
            .bind(&filter.created_by)
            .bind(&filter.tag)
            .bind(&filter.parent_task_id)
            .bind(filter.limit)
            .bind(filter.offset)
            .bind(filter.exclude_status.map(TaskStatus::as_str))
            .bind(&filter.followed_by)
            .bind(&TaskRelationType::PARENT_WIRE[..])
            .fetch_all(&self.pool)
            .await?;

        let total = rows.first().map_or(0, |r| r.total_count);

        // Skip only the total-only row. A conversion that fails for any other
        // reason means a `NOT NULL` column of `tasks` came back NULL, which
        // must fail loudly — silently skipping it would drop a task from the
        // page while leaving it counted in the total.
        let mut tasks: Vec<Task> = Vec::with_capacity(rows.len());
        for row in rows {
            if row.is_total_only() {
                continue;
            }
            let task_id = row.task_id.clone().unwrap_or_default();
            tasks.push(row.into_task().ok_or_else(|| {
                sqlx::Error::Decode(
                    format!(
                        "task row `{task_id}` has a NULL or unknown value in a NOT NULL column"
                    )
                    .into(),
                )
            })?);
        }

        Ok((tasks, total))
    }

    async fn update_task(
        &self,
        task_id: &str,
        patch: &TaskPatch,
        ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error> {
        moatless_core::clearance::log_unreached(ctx, "task_write", &[task_id]);
        // Per-field UPDATE statements (type safety), each scoped by one filter:
        // `owner_filter` when the patch carries an owner-only field, so a
        // mixed patch cannot land its other fields without it.
        // `first_affected` takes the first non-empty field's `rows_affected`
        // — valid since every statement shares one `WHERE`. One transaction:
        // the listing change and mutation must commit together or not at all.
        let mut tx = self.pool.begin().await?;
        let ctrl = if patch.owner_only() {
            moatless_core::db::access_control::owner_filter(ScopedEntity::Task, "", 3)
        } else {
            moatless_core::db::access_control::write_filter(ScopedEntity::Task, "", 3)
        };
        let ctrl_sql = ctrl.sql();
        let mut first_affected: Option<u64> = None;

        macro_rules! run_field {
            ($set_clause:expr, $value:expr) => {{
                let sql = format!(
                    "UPDATE tasks SET {}, updated_at = NOW() WHERE task_id = $1 AND {}",
                    $set_clause, ctrl_sql
                );
                let res = sqlx::query(AssertSqlSafe(sql))
                    .bind(task_id)
                    .bind($value)
                    .bind(ctx.is_admin)
                    .bind(&ctx.user_id)
                    .bind(ctx.clearance.enforced_reach())
                    .execute(&mut *tx)
                    .await?;
                if first_affected.is_none() {
                    first_affected = Some(res.rows_affected());
                }
            }};
        }

        if let Some(ref status) = patch.status {
            // `closed_at` is a fact of `status`, so the write that sets one
            // sets the other. `COALESCE` keeps the original time on a
            // close-to-close write: a task already closed was closed then.
            run_field!(
                if *status == TaskStatus::Closed {
                    "status = $2, closed_at = COALESCE(closed_at, NOW())"
                } else {
                    "status = $2, closed_at = NULL"
                },
                status.as_str()
            );
        }
        if let Some(ref name) = patch.name {
            run_field!("name = $2", name);
        }
        if let Some(ref branch) = patch.branch {
            run_field!("branch = $2", branch);
        }
        if let Some(ref description) = patch.description {
            run_field!("description = $2", description);
        }
        if let Some(last_message_at) = patch.last_message_at {
            // `tasks.last_message_at` is text: see `parse_timestamp`.
            run_field!(
                "last_message_at = $2",
                last_message_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            );
        }
        if let Some(total_cost_usd) = patch.total_cost_usd {
            run_field!("total_cost_usd = $2", total_cost_usd);
        }
        let mut published_children: Vec<String> = Vec::new();
        if let Some(ref visibility) = patch.visibility {
            run_field!("visibility = $2", visibility.as_str());
            if *visibility == Visibility::Public && first_affected.is_some_and(|n| n > 0) {
                published_children = publish_children(&mut tx, task_id, ctrl_sql, ctx).await?;
            }
        }
        if let Some(ref short_id) = patch.short_id {
            run_field!("short_id = $2", short_id);
        }
        if let Some(ref model) = patch.model {
            run_field!("model = $2", model);
        }
        if let Some(ref append_system_prompt) = patch.append_system_prompt {
            run_field!("append_system_prompt = $2", append_system_prompt);
        }
        if let Some(ttl_minutes) = patch.ttl_minutes {
            run_field!("ttl_minutes = $2", ttl_minutes);
        }
        if let Some(close_after_settled_days) = patch.close_after_settled_days {
            run_field!("close_after_settled_days = $2", close_after_settled_days);
        }
        if let Some(runtime_mode) = patch.runtime_mode {
            run_field!(
                "agent_properties = agent_properties || jsonb_build_object('runtimeMode', $2::text)",
                runtime_mode.as_str()
            );
        }
        // `status` ran first, so `first_affected` is whether it moved.
        if patch.status == Some(TaskStatus::Closed) && first_affected.is_some_and(|n| n > 0) {
            remove_task_secrets(&mut tx, task_id, TaskSecretRemoval::Closed).await?;
        }
        // Last, after every `tasks` statement above — `record_change`'s "call
        // this last". Gated twice: on `rows_affected`, because a patch the
        // caller may not control moves nothing; and on `touches_listing`,
        // because most of this patch is not sidebar-visible and the busiest of
        // those paths runs once per turn.
        if patch.touches_listing() && first_affected.is_some_and(|n| n > 0) {
            moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
        }
        for child in &published_children {
            moatless_core::change_feed::listing::record_change(&mut tx, child).await?;
        }
        tx.commit().await?;

        // Empty patch: caller read-checked the task first; return true.
        Ok(first_affected.is_none_or(|n| n > 0))
    }

    async fn recompute_total_cost(&self, task_id: &str) -> Result<(), sqlx::Error> {
        // Only turns whose `totalCostUsd` is a JSON number contribute; a turn
        // that never priced (missing key, JSON null) is skipped, not summed as
        // zero-or-error. `COALESCE` keeps a task with no priced turns at 0.
        sqlx::query(
            "UPDATE tasks SET total_cost_usd = COALESCE((\
                 SELECT SUM((metrics->>'totalCostUsd')::float8) \
                 FROM task_turns \
                 WHERE task_id = $1 AND jsonb_typeof(metrics->'totalCostUsd') = 'number'\
             ), 0), updated_at = NOW() \
             WHERE task_id = $1",
        )
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn update_status_if_not_closed(
        &self,
        task_id: &str,
        new_status: TaskStatus,
        ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error> {
        moatless_core::clearance::log_unreached(ctx, "task_write", &[task_id]);
        let ctrl = moatless_core::db::access_control::write_filter(ScopedEntity::Task, "", 4);
        // `closed_at` is a fact of `status` — the same rule `update_task`
        // applies. Without it this path leaves the two disagreeing: a task
        // closed here would be archived with no time to show for it, and a
        // reopen here would keep the old close time and stay in the archive.
        let closed_at = if new_status == TaskStatus::Closed {
            "COALESCE(closed_at, NOW())"
        } else {
            "NULL"
        };
        let sql = format!(
            "UPDATE tasks SET status = $2, closed_at = {closed_at}, updated_at = NOW() \
             WHERE task_id = $1 AND status <> $3 AND {}",
            ctrl.sql()
        );
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query(AssertSqlSafe(sql))
            .bind(task_id)
            .bind(new_status.as_str())
            .bind(TaskStatus::Closed.as_str())
            .bind(ctx.is_admin)
            .bind(&ctx.user_id)
            .bind(ctx.clearance.enforced_reach())
            .execute(&mut *tx)
            .await?;
        // Only when the guard let the flip through: a task already `closed`
        // matches nothing here, and a no-op must not advance the position.
        // Last, after the `tasks` row lock — `record_change`'s "call this last".
        if res.rows_affected() > 0 {
            if new_status == TaskStatus::Closed {
                remove_task_secrets(&mut tx, task_id, TaskSecretRemoval::Closed).await?;
            }
            moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    async fn name_if_unnamed(&self, task_id: &str, name: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let named = sqlx::query(
            "UPDATE tasks SET name = $2, updated_at = NOW() \
             WHERE task_id = $1 AND (name IS NULL OR btrim(name) = '')",
        )
        .bind(task_id)
        .bind(name)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        // Last, after the `tasks` write — `record_change`'s "call this last".
        if named {
            moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(named)
    }

    async fn close_if_unused(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<bool, sqlx::Error> {
        moatless_core::clearance::log_unreached(ctx, "task_write", &[task_id]);
        let ctrl = moatless_core::db::access_control::owner_filter(ScopedEntity::Task, "", 3);
        let sql = format!(
            "UPDATE tasks SET status = $2 WHERE task_id = $1 AND {} \
             AND NOT EXISTS (SELECT 1 FROM task_inbox WHERE task_id = $1) \
             AND NOT EXISTS (SELECT 1 FROM task_turns WHERE task_id = $1 AND turn_number > COALESCE((SELECT at_turn FROM task_forks WHERE task_id = $1), 0)) \
             AND NOT EXISTS (SELECT 1 FROM trajectory_sessions s JOIN trajectory_events e ON e.session_id = s.id WHERE s.task_id = $1) \
             AND NOT EXISTS (SELECT 1 FROM conversation_messages m LEFT JOIN task_events e ON e.event_id = m.task_event_id WHERE m.task_id = $1 AND (m.frozen OR e.task_id = $1))",
            ctrl.sql()
        );
        Ok(sqlx::query(AssertSqlSafe(sql))
            .bind(task_id)
            .bind(TaskStatus::Closed.as_str())
            .bind(ctx.is_admin)
            .bind(&ctx.user_id)
            .bind(ctx.clearance.enforced_reach())
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    async fn side_chat_ids(&self, task_id: &str) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT from_task_id FROM task_relations WHERE to_task_id = $1 AND relation_type = $2 AND context -> 'side_chat' = 'true'::jsonb")
            .bind(task_id).bind(TaskRelationType::ForkedFrom.as_str()).fetch_all(&self.pool).await
    }

    async fn delete_task(&self, task_id: &str, ctx: &ScopeContext) -> Result<bool, sqlx::Error> {
        moatless_core::clearance::log_unreached(ctx, "task_write", &[task_id]);
        let ctrl = moatless_core::db::access_control::owner_filter(ScopedEntity::Task, "", 2);
        let sql = format!(
            "DELETE FROM tasks WHERE task_id = $1 AND {} RETURNING task_id, sandbox_id",
            ctrl.sql()
        );
        let mut tx = self.pool.begin().await?;
        let parents = super::relations_dao::parent_ids(&mut tx, task_id).await?;
        let deleted: Option<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(task_id)
            .bind(ctx.is_admin)
            .bind(&ctx.user_id)
            .bind(ctx.clearance.enforced_reach())
            .fetch_optional(&mut *tx)
            .await?;
        let did_delete = deleted.is_some();
        if let Some((deleted_task_id, sandbox_id)) = deleted {
            crate::conversation::dao::delete_task(&mut tx, &deleted_task_id).await?;
            super::removal_dao::delete_transcript(&mut tx, &deleted_task_id).await?;
            // No foreign key cascades these per-person rows.
            sqlx::query("DELETE FROM task_tags WHERE task_id = $1")
                .bind(&deleted_task_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM task_follows WHERE task_id = $1")
                .bind(&deleted_task_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM task_read_receipts WHERE task_id = $1")
                .bind(&deleted_task_id)
                .execute(&mut *tx)
                .await?;
            if let Some(sandbox_id) = sandbox_id {
                let sandbox_exists: Option<String> = sqlx::query_scalar(
                    "SELECT sandbox_id FROM sandboxes WHERE sandbox_id = $1 FOR UPDATE",
                )
                .bind(&sandbox_id)
                .fetch_optional(&mut *tx)
                .await?;
                if sandbox_exists.is_some() {
                    let has_remaining_members: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM tasks WHERE sandbox_id = $1)",
                    )
                    .bind(&sandbox_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    if !has_remaining_members {
                        sqlx::query("DELETE FROM sandboxes WHERE sandbox_id = $1")
                            .bind(&sandbox_id)
                            .execute(&mut *tx)
                            .await?;
                    }
                }
            }

            // The record outlives the Task it names — `task_listing_changes`
            // has no foreign key so a deletion stays replayable: a watching
            // client re-reads this id, finds nothing, and drops its row.
            super::removal_dao::record_deletion(&mut tx, &deleted_task_id, &parents).await?;
        }
        tx.commit().await?;
        Ok(did_delete)
    }

    async fn exists_by_short_id(&self, short_id: &str) -> Result<bool, sqlx::Error> {
        let row: (bool,) = sqlx::query_as("SELECT EXISTS(SELECT 1 FROM tasks WHERE short_id = $1)")
            .bind(short_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.0)
    }

    async fn get_created_times(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
            r#"SELECT task_id, COALESCE(created_at_db, NOW()) AS created_at
               FROM tasks WHERE task_id = ANY($1)"#,
        )
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().collect())
    }

    async fn get_sandbox_started_times(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
            r#"SELECT t.task_id, s.started_at
               FROM tasks t
               JOIN sandboxes s ON s.sandbox_id = t.sandbox_id
               WHERE t.task_id = ANY($1) AND s.started_at IS NOT NULL"#,
        )
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().collect())
    }

    async fn get_sandbox_intents(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, SandboxIntentView>, sqlx::Error> {
        super::sandbox_intent_dao::load(&self.pool, task_ids).await
    }

    async fn get_ttl_minutes_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows: Vec<(String, i32)> =
            sqlx::query_as(r#"SELECT task_id, ttl_minutes FROM tasks WHERE task_id = ANY($1)"#)
                .bind(task_ids)
                .fetch_all(&self.pool)
                .await?;

        Ok(rows.into_iter().collect())
    }

    async fn get_close_after_settled_days_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows: Vec<(String, i32)> = sqlx::query_as(
            r#"SELECT task_id, close_after_settled_days FROM tasks WHERE task_id = ANY($1)"#,
        )
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().collect())
    }

    async fn get_cold_after_hours_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }

        // `IS NOT NULL` rather than mapping to a sentinel: an unset column is
        // the same answer as an absent task, and both mean "deployment default".
        let rows: Vec<(String, i32)> = sqlx::query_as(
            r#"SELECT task_id, cold_after_hours FROM tasks
               WHERE task_id = ANY($1) AND cold_after_hours IS NOT NULL"#,
        )
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().collect())
    }

    async fn get_settle_after_hours_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, i32>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows: Vec<(String, i32)> = sqlx::query_as(
            r#"SELECT task_id, settle_after_hours FROM tasks
               WHERE task_id = ANY($1) AND settle_after_hours IS NOT NULL"#,
        )
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().collect())
    }

    async fn get_settled_since_map(
        &self,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error> {
        settle_dao::settled_since(&self.pool, task_ids).await
    }

    async fn is_settled_for(&self, user_id: &str, task_id: &str) -> Result<bool, sqlx::Error> {
        settle_dao::is_settled_for(&self.pool, user_id, task_id).await
    }

    async fn auto_settle_task(
        &self,
        task_id: &str,
        at: DateTime<Utc>,
        idle_since: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        settle_dao::auto_settle(&self.pool, task_id, at, idle_since).await
    }

    async fn list_open_task_ids(&self) -> Result<Vec<String>, sqlx::Error> {
        let rows: Vec<(String,)> = sqlx::query_as(r#"SELECT task_id FROM tasks WHERE status = $1"#)
            .bind(TaskStatus::Open.as_str())
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    async fn list_sandbox_members(
        &self,
        sandbox_ids: &[String],
    ) -> Result<Vec<(String, String)>, sqlx::Error> {
        // `error` joins `open` because a member whose last turn failed still
        // holds its checkout and its registered commands.
        sqlx::query_as(
            r#"
            SELECT task_id, sandbox_id
            FROM tasks
            WHERE sandbox_id = ANY($1)
              AND status = ANY($2)
            "#,
        )
        .bind(sandbox_ids)
        .bind(&TaskStatus::LIVE_WIRE[..])
        .fetch_all(&self.pool)
        .await
    }

    async fn sandbox_to_stop_when_done(
        &self,
        task_id: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        // Three busy axes, read in one statement so none opens between
        // checks: any Member's running commands (idle reaper defers), an
        // `active` turn (redelivered completion racing a newer run), and a
        // user message past the last turn's `ended_at` (owed, not yet opened —
        // see `moatless_types::running::turn_is_owed`).
        sqlx::query_scalar(
            r#"
            SELECT s.sandbox_id
            FROM tasks t
            JOIN sandboxes s ON s.sandbox_id = t.sandbox_id
            WHERE t.task_id = $1
              AND s.stop_when_done
              AND NOT EXISTS (
                    SELECT 1
                    FROM task_running_commands r
                    JOIN tasks m ON m.task_id = r.task_id
                    WHERE m.sandbox_id = s.sandbox_id
                      AND r.running > 0
              )
              AND NOT EXISTS (
                    SELECT 1
                    FROM task_turns tt
                    WHERE tt.task_id = t.task_id
                      AND tt.status = ANY($2)
              )
              AND NOT EXISTS (
                    SELECT 1
                    FROM task_inbox m
                    WHERE m.task_id = t.task_id
                      AND m.status IN ('pending', 'delivered')
                      AND (
                            NOT EXISTS (
                                  SELECT 1
                                  FROM task_turns tt
                                  WHERE tt.task_id = t.task_id
                            )
                            OR m.created_at > (
                                  SELECT tt.ended_at
                                  FROM task_turns tt
                                  WHERE tt.task_id = t.task_id
                                  ORDER BY tt.turn_number DESC
                                  LIMIT 1
                            )
                      )
              )
              AND NOT EXISTS (
                    SELECT 1
                    FROM tasks peer
                    WHERE peer.sandbox_id = s.sandbox_id
                      AND peer.task_id <> t.task_id
                      AND peer.status = ANY($3)
              )
            "#,
        )
        .bind(task_id)
        .bind(&TurnStatus::OPEN_WIRE[..])
        .bind(&TaskStatus::LIVE_WIRE[..])
        .fetch_optional(&self.pool)
        .await
    }

    async fn mark_task_read(
        &self,
        user_id: &str,
        task_id: &str,
        read_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        read_receipt_dao::mark_read(&self.pool, user_id, task_id, read_at).await
    }

    async fn mark_task_unread(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error> {
        read_receipt_dao::mark_unread(&self.pool, user_id, task_id).await
    }

    async fn get_read_receipts(
        &self,
        user_id: &str,
        task_ids: &[String],
    ) -> Result<HashMap<String, DateTime<Utc>>, sqlx::Error> {
        read_receipt_dao::read_receipts(&self.pool, user_id, task_ids).await
    }

    async fn follow_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query(
            r#"INSERT INTO task_follows (user_id, task_id)
               VALUES ($1, $2)
               ON CONFLICT (user_id, task_id) DO NOTHING"#,
        )
        .bind(user_id)
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        // Following is the one change that alters the *membership* of a sidebar
        // rather than the contents of a row already in it, so a client that
        // handles everything else can still miss this one. `ON CONFLICT DO
        // NOTHING` makes the call idempotent; recording on the effect rather
        // than the call keeps a re-follow from advancing the position.
        if res.rows_affected() > 0 {
            moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn unfollow_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query(r#"DELETE FROM task_follows WHERE user_id = $1 AND task_id = $2"#)
            .bind(user_id)
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        // The row leaves this person's listing and nobody else's. The delivery
        // path re-reads it per viewer, so the one whose follow this was finds
        // nothing and the rest see no change at all.
        if res.rows_affected() > 0 {
            moatless_core::change_feed::listing::record_change(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn settle_task(
        &self,
        user_id: &str,
        task_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        settle_dao::settle(&self.pool, user_id, task_id, at).await
    }

    async fn unsettle_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error> {
        settle_dao::unsettle(&self.pool, user_id, task_id).await
    }

    async fn set_auto_settle(
        &self,
        user_id: &str,
        task_id: &str,
        enabled: bool,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        settle_dao::set_auto_settle(&self.pool, user_id, task_id, enabled, at).await
    }

    async fn snooze_task(
        &self,
        user_id: &str,
        task_id: &str,
        until: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        snooze_dao::snooze(&self.pool, user_id, task_id, until, at).await
    }

    async fn unsnooze_task(
        &self,
        user_id: &str,
        task_id: &str,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        snooze_dao::unsnooze(&self.pool, user_id, task_id, at).await
    }

    async fn pin_task(
        &self,
        user_id: &str,
        task_id: &str,
        order_key: Option<String>,
        at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        pin_dao::pin(&self.pool, user_id, task_id, order_key, at).await
    }

    async fn unpin_task(&self, user_id: &str, task_id: &str) -> Result<(), sqlx::Error> {
        pin_dao::unpin(&self.pool, user_id, task_id).await
    }

    async fn set_task_group(
        &self,
        user_id: &str,
        task_id: &str,
        group: Option<TaskGroup>,
        expected: GroupExpectation,
    ) -> Result<GroupChange, sqlx::Error> {
        group_dao::set_group(&self.pool, user_id, task_id, group.as_ref(), &expected).await
    }

    async fn group_with_parent(
        &self,
        user_id: &str,
        task_id: &str,
        parent_task_id: &str,
    ) -> Result<Option<TaskGroup>, sqlx::Error> {
        group_dao::group_with_parent(&self.pool, user_id, task_id, parent_task_id).await
    }

    async fn set_order_key(
        &self,
        user_id: &str,
        task_id: &str,
        slot: OrderSlot,
        order_key: &str,
    ) -> Result<(), sqlx::Error> {
        pin_dao::set_order_key(&self.pool, user_id, task_id, slot, order_key).await
    }

    async fn clear_snoozed_for_follower(
        &self,
        user_id: &str,
        task_id: &str,
    ) -> Result<(), sqlx::Error> {
        snooze_dao::clear(&self.pool, user_id, task_id).await
    }

    async fn get_followed(
        &self,
        user_id: &str,
        task_ids: &[String],
    ) -> Result<std::collections::HashSet<String>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }

        let rows: Vec<(String,)> = sqlx::query_as(
            r#"SELECT task_id
               FROM task_follows
               WHERE user_id = $1 AND task_id = ANY($2)"#,
        )
        .bind(user_id)
        .bind(task_ids)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().map(|(id,)| id).collect())
    }
}

pub(crate) use super::settle_dao::clear_settled_for_all_followers;

/// The store over a pool. Every fixture in [`crate::task::test_support`] builds
/// on it.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn store_over(pool: &DbPool) -> PgTaskDao {
    PgTaskDao::new(pool.clone())
}

/// Make every `created_by` descendant of `task_id` that `ctrl_sql` lets `ctx`
/// own public, returning the ids it changed. A Sandbox's driver must read
/// each Member it serves (`resolve_sandbox_membership`), so a private subtask
/// under a public parent locks the subtask out once a visitor drives.
async fn publish_children(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    ctrl_sql: &str,
    ctx: &ScopeContext,
) -> Result<Vec<String>, sqlx::Error> {
    // `$2` is unused: `ctrl_sql` was built to start at `$3`, as `run_field!`'s.
    let sql = format!(
        "WITH RECURSIVE descendants(child_id) AS ( \
             SELECT from_task_id FROM task_relations \
              WHERE to_task_id = $1 AND relation_type = $6 \
             UNION \
             SELECT r.from_task_id FROM task_relations r \
               JOIN descendants d ON r.to_task_id = d.child_id \
              WHERE r.relation_type = $6 \
         ) \
         UPDATE tasks SET visibility = $2, updated_at = NOW() \
          WHERE task_id IN (SELECT child_id FROM descendants) \
            AND visibility <> $2 AND {ctrl_sql} \
         RETURNING task_id"
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(task_id)
        .bind(Visibility::Public.as_str())
        .bind(ctx.is_admin)
        .bind(&ctx.user_id)
        .bind(ctx.clearance.enforced_reach())
        .bind(TaskRelationType::CreatedBy.as_str())
        .fetch_all(&mut *tx)
        .await
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_sandbox_row_db_tests.rs"]
mod dao_sandbox_row_db_tests;

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_db_tests.rs"]
mod dao_db_tests;
