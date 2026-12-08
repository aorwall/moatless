//! The scoped single-Task reads: one row, or one column of it, under an
//! access rule from `moatless_core::db::access_control`.

use sqlx::AssertSqlSafe;

use super::dao::{PgTaskDao, TaskDao};
use super::models::{Task, TaskRow, TaskStatus};
use moatless_types::access_control::{ScopeContext, ScopedEntity};

/// The E-(b) session-gate port over `TaskDao`: `verify_handler` (identity)
/// holds `Arc<dyn PreviewAccess>`, not a `TaskDao`, so identity keeps no `task`
/// import.
#[async_trait::async_trait]
impl moatless_core::http_auth::PreviewAccess for PgTaskDao {
    async fn may_access_task(&self, task_id: &str, ctx: &ScopeContext) -> bool {
        // `find_by_id` is already scope-filtered, so a task `ctx` cannot see
        // returns `None`. Fail-closed on a DB error, matching the handler's prior
        // `map_err(|_| Forbidden)`.
        matches!(self.find_by_id(task_id, ctx).await, Ok(Some(_)))
    }
}

/// How long a Sandbox's reach may take to read on each of its requests; a
/// timeout leaves it an empty reach (`moatless_core::clearance::read`).
const MEMBERS_STATEMENT_TIMEOUT: &str = "2s";

impl PgTaskDao {
    /// The Tasks whose Sandbox is `sandbox_id`, and with `tree` every Task
    /// they created through a `created_by` relation, ordered by id. Unscoped:
    /// a Sandbox's reach, read for the caller holding its token.
    pub(super) async fn members_of(
        &self,
        sandbox_id: &str,
        tree: bool,
    ) -> Result<Vec<String>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(MEMBERS_STATEMENT_TIMEOUT)
            .execute(&mut *tx)
            .await?;
        // `UNION`, not `UNION ALL`: it ends the recursion on a relation cycle.
        let members = sqlx::query_scalar(
            "WITH RECURSIVE reach(task_id) AS (
                 SELECT task_id FROM tasks WHERE sandbox_id = $1 OR task_id = $1
                 UNION
                 SELECT r.from_task_id FROM task_relations r
                   JOIN reach ON r.to_task_id = reach.task_id
                  WHERE $2 AND r.relation_type = 'created_by'
             )
             SELECT task_id FROM reach ORDER BY task_id",
        )
        .bind(sandbox_id)
        .bind(tree)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(members)
    }

    /// Whether `task_id` created a Task whose Sandbox is `sandbox_id`, itself
    /// or through any chain of `created_by` relations. Unscoped: the caller
    /// holds that Sandbox's token.
    pub(super) async fn ancestor_of(
        &self,
        task_id: &str,
        sandbox_id: &str,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(MEMBERS_STATEMENT_TIMEOUT)
            .execute(&mut *tx)
            .await?;
        // `UNION`, not `UNION ALL`: it ends the recursion on a relation cycle.
        let created = sqlx::query_scalar(
            "WITH RECURSIVE up(task_id) AS (
                 SELECT task_id FROM tasks WHERE sandbox_id = $1 OR task_id = $1
                 UNION
                 SELECT r.to_task_id FROM task_relations r
                   JOIN up ON r.from_task_id = up.task_id
                  WHERE r.relation_type = 'created_by'
             )
             SELECT EXISTS (SELECT 1 FROM up WHERE task_id = $2)",
        )
        .bind(sandbox_id)
        .bind(task_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(created)
    }

    /// One Task under whichever rule `grant` states. `grant` must start at
    /// `$2`, since `task_id` takes `$1`; any other start binds the wrong
    /// positions.
    pub(super) async fn find_under(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
        grant: &moatless_core::db::access_control::AccessFilter,
    ) -> Result<Option<Task>, sqlx::Error> {
        // `SELECT *` changes cached result metadata on additive migrations,
        // breaking surviving replicas with `cached plan must not change result type`.
        let sql = format!(
            "SELECT task_id, short_id, created_at, last_message_at, agent_profile,
                    repository_id, workspace_id, sandbox_id, checkout_mode, status,
                    total_cost_usd, template_id, name, description,
                    branch, model, created_by, reporter_user_id,
                    visibility, owner_user_id, run_as_user_id, created_at_db,
                    updated_at, append_system_prompt, headless, ttl_minutes,
                    close_after_settled_days, settle_after_hours, loop_id, skills,
                    memory_preload, agent_properties
             FROM tasks WHERE task_id = $1 AND {}",
            grant.sql()
        );
        let mut query = sqlx::query_as::<_, TaskRow>(AssertSqlSafe(sql))
            .bind(task_id)
            .bind(ctx.is_admin)
            .bind(&ctx.user_id)
            .bind(ctx.clearance.enforced_reach());
        if grant.broad() {
            query = query.bind(ctx.clearance.enforced_breadth());
        }
        let row = query.fetch_optional(&self.pool).await?;
        if row.is_some() {
            moatless_core::clearance::log_unreached(ctx, "task", &[task_id]);
        }
        row.map(Task::try_from).transpose()
    }

    /// The status of the Task [`TaskDao::find_by_id`] would return.
    pub(super) async fn status_under(
        &self,
        task_id: &str,
        ctx: &ScopeContext,
    ) -> Result<Option<TaskStatus>, sqlx::Error> {
        #[derive(sqlx::FromRow)]
        struct StatusRow {
            #[sqlx(try_from = "String")]
            status: TaskStatus,
        }
        let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "", 2);
        let sql = format!(
            "SELECT status FROM tasks WHERE task_id = $1 AND {}",
            access.sql()
        );
        let row: Option<StatusRow> = sqlx::query_as(AssertSqlSafe(sql))
            .bind(task_id)
            .bind(ctx.is_admin)
            .bind(&ctx.user_id)
            .bind(ctx.clearance.enforced_reach())
            .bind(ctx.clearance.enforced_breadth())
            .fetch_optional(&self.pool)
            .await?;
        if row.is_some() {
            moatless_core::clearance::log_unreached(ctx, "task", &[task_id]);
        }
        Ok(row.map(|row| row.status))
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "access_dao_db_tests.rs"]
mod access_dao_db_tests;

#[cfg(all(test, feature = "db-tests"))]
#[path = "clearance_db_tests.rs"]
mod clearance_db_tests;
