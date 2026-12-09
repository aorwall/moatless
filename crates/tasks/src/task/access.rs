//! Each Task's Task access: compiled once by `TaskCreationService::create`
//! through [`AccessCompiler`], stored in `tasks.access`, and read back by
//! the gates through [`TaskAccesses`].

use async_trait::async_trait;
use moatless_access::TaskAccess;
use moatless_types::store::StoreError;
use sqlx::PgPool;

use super::stored_access_dao as dao;

/// What a Task's access is compiled from, besides the deployment's policies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessSubject {
    pub task_id: String,
    pub workspace_id: String,
    pub owner_user_id: Option<String>,
    pub run_as_user_id: Option<String>,
    pub loop_id: Option<String>,
    /// The `created_by` parent, whose stored access this Task's meets.
    pub parent_task_id: Option<String>,
    pub public: bool,
}

/// A compiled access, beside the profile today's rules pick without it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiled {
    pub access: TaskAccess,
    /// The Workspace's profile, else the role default: what the sandbox
    /// runs on while access only compiles.
    pub today: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AccessCompileError {
    /// The policies the Task meets leave it nothing to run with.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Compiles a Task's access from the deployment's policies and what the
/// Task names. The host implements it, since it reads users and Loops.
#[cfg_attr(any(test, feature = "test-support"), mockall::automock)]
#[async_trait]
pub trait AccessCompiler: Send + Sync {
    async fn compile(&self, subject: &AccessSubject) -> Result<Compiled, AccessCompileError>;
}

/// How many Tasks one [`TaskAccesses::backfill`] run compiled and stored,
/// how many it left uncompiled, and how many stored accesses that no longer
/// read it compiled again.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Backfilled {
    pub stored: usize,
    pub refused: usize,
    pub recompiled: usize,
}

/// The stored Task access of each Task, as the gates read it.
#[derive(Clone)]
pub struct TaskAccesses {
    pool: PgPool,
}

impl TaskAccesses {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The stored access of the Task `task_id`; `None` until it is compiled,
    /// and an error for a stored value that does not read.
    pub async fn of_task(&self, task_id: &str) -> Result<Option<TaskAccess>, StoreError> {
        match self.stored(task_id).await? {
            Stored::Compiled(access) => Ok(Some(*access)),
            Stored::Uncompiled => Ok(None),
            Stored::Unreadable(e) => Err(StoreError::new(format!("tasks.access: {e}"))),
        }
    }

    /// The stored access of the Task `task_id`, telling a value that does not
    /// read apart from a failed query.
    pub async fn stored(&self, task_id: &str) -> Result<Stored, StoreError> {
        let stored = dao::of_task(&self.pool, task_id)
            .await
            .map_err(|e| StoreError::with_source("task access", e))?;
        Ok(match stored {
            None => Stored::Uncompiled,
            Some(json) => match TaskAccess::from_stored(&json) {
                Ok(access) => Stored::Compiled(Box::new(access)),
                Err(e) => Stored::Unreadable(e),
            },
        })
    }

    /// [`Self::stored`], compiling a value that does not read again through
    /// `compiler` first, as [`Self::backfill`] does: a Task an older replica
    /// wrote after this one's backfill, during a rollout, reads on first use.
    pub async fn stored_compiling(
        &self,
        task_id: &str,
        compiler: &dyn AccessCompiler,
    ) -> Result<Stored, StoreError> {
        let stored = self.stored(task_id).await?;
        if !matches!(stored, Stored::Unreadable(_)) {
            return Ok(stored);
        }
        let Some(json) = dao::of_task(&self.pool, task_id)
            .await
            .map_err(|e| StoreError::with_source("task access", e))?
        else {
            return Ok(Stored::Uncompiled);
        };
        let unreadable = std::collections::HashMap::from([(task_id.to_string(), json)]);
        self.recompile(compiler, &unreadable).await?;
        self.stored(task_id).await
    }

    /// The stored access of the Task that founded the Sandbox `sandbox_id`,
    /// whose access every Task joining it runs under. A Sandbox is created
    /// under its founding Task's id (`TaskDao::insert_task`), so this is that
    /// Task's row, whoever has left the Sandbox since.
    pub async fn of_sandbox(&self, sandbox_id: &str) -> Result<Option<TaskAccess>, StoreError> {
        self.of_task(sandbox_id).await
    }

    /// Compile and store the access of every Task that has none, parents
    /// before children, open Tasks first, then closed ones, which can still be
    /// a fork source or a parent; first, compile again any stored access that
    /// no longer reads. A refused Task keeps its value. `None` when another
    /// replica holds the lock.
    pub async fn backfill(
        &self,
        compiler: &dyn AccessCompiler,
    ) -> Result<Option<Backfilled>, StoreError> {
        let store = |e| StoreError::with_source("task access backfill", e);
        let mut lock = self.pool.acquire().await.map_err(store)?;
        let locked = dao::try_lock_backfill(&mut lock, BACKFILL_LOCK)
            .await
            .map_err(store)?;
        if !locked {
            return Ok(None);
        }
        let done = match self.recompile_unreadable(compiler).await {
            Ok(recompiled) => self
                .backfill_batches(compiler)
                .await
                .map(|done| Backfilled { recompiled, ..done }),
            Err(e) => Err(e),
        };
        // Dropping the connection would also release it, but only once the
        // pool closes the connection, not when it takes it back.
        let unlocked = dao::unlock_backfill(&mut lock, BACKFILL_LOCK).await;
        if let Err(error) = unlocked {
            tracing::warn!(%error, "Could not release the Task access backfill lock");
            lock.close_on_drop();
        }
        done.map(Some)
    }

    /// Compile again every Task whose stored access does not read, oldest
    /// first; one refused keeps its unreadable value. Decodes every stored
    /// access under the backfill lock, so its cost grows with `tasks`.
    async fn recompile_unreadable(
        &self,
        compiler: &dyn AccessCompiler,
    ) -> Result<usize, StoreError> {
        let store = |e| StoreError::with_source("task access", e);
        let mut unreadable = std::collections::HashMap::new();
        let mut after = String::new();
        loop {
            let rows = dao::stored_after(&self.pool, &after, BACKFILL_BATCH)
                .await
                .map_err(store)?;
            let Some((last, _)) = rows.last() else {
                break;
            };
            after = last.clone();
            for (task_id, json) in rows {
                if let Err(reason) = TaskAccess::from_stored(&json) {
                    tracing::debug!(%task_id, %reason, "Task access backfill: stored access does not read");
                    unreadable.insert(task_id, json);
                }
            }
        }
        self.recompile(compiler, &unreadable).await
    }

    /// Compile again each Task of `unreadable`, keyed by id to the stored
    /// value that does not read, oldest first, replacing that value only.
    async fn recompile(
        &self,
        compiler: &dyn AccessCompiler,
        unreadable: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Result<usize, StoreError> {
        let store = |e| StoreError::with_source("task access", e);
        if unreadable.is_empty() {
            return Ok(0);
        }
        let ids: Vec<String> = unreadable.keys().cloned().collect();
        let mut recompiled = 0;
        for row in dao::subjects(&self.pool, &ids).await.map_err(store)? {
            let Some(stored) = unreadable.get(&row.task_id) else {
                continue;
            };
            let subject = subject_of(row);
            match compiler.compile(&subject).await {
                Ok(compiled) => {
                    dao::replace_unreadable(&self.pool, &subject.task_id, stored, &compiled.access)
                        .await
                        .map_err(store)?;
                    recompiled += 1;
                }
                Err(AccessCompileError::Refused(reason)) => {
                    tracing::warn!(task_id = %subject.task_id, %reason, "Task access backfill: an unreadable stored access did not compile again");
                }
                Err(AccessCompileError::Store(e)) => return Err(e),
            }
        }
        Ok(recompiled)
    }

    /// Open Tasks, then closed ones, in passes until one refuses nothing or
    /// stores nothing: an open child refuses until its closed parent, compiled
    /// after it, has access, so each switch in an ancestry takes a pass.
    async fn backfill_batches(
        &self,
        compiler: &dyn AccessCompiler,
    ) -> Result<Backfilled, StoreError> {
        let mut done = Backfilled::default();
        loop {
            let pass = self.backfill_pass(compiler).await?;
            done.stored += pass.stored;
            done.refused = pass.refused;
            if pass.stored == 0 || pass.refused == 0 {
                return Ok(done);
            }
        }
    }

    async fn backfill_pass(&self, compiler: &dyn AccessCompiler) -> Result<Backfilled, StoreError> {
        let mut done = Backfilled::default();
        for closed in [false, true] {
            self.backfill_status(compiler, closed, &mut done).await?;
        }
        Ok(done)
    }

    async fn backfill_status(
        &self,
        compiler: &dyn AccessCompiler,
        closed: bool,
        done: &mut Backfilled,
    ) -> Result<(), StoreError> {
        let mut refused = Vec::new();
        loop {
            let rows = dao::uncompiled(&self.pool, closed, &refused, BACKFILL_BATCH)
                .await
                .map_err(|e| StoreError::with_source("task access", e))?;
            if rows.is_empty() {
                break;
            }
            self.backfill_rows(compiler, rows, done, &mut refused)
                .await?;
        }
        Ok(())
    }

    async fn backfill_rows(
        &self,
        compiler: &dyn AccessCompiler,
        rows: Vec<dao::Uncompiled>,
        done: &mut Backfilled,
        refused: &mut Vec<String>,
    ) -> Result<(), StoreError> {
        for row in rows {
            let subject = subject_of(row);
            match compiler.compile(&subject).await {
                Ok(compiled) => {
                    dao::store_access(&self.pool, &subject.task_id, &compiled.access)
                        .await
                        .map_err(|e| StoreError::with_source("task access", e))?;
                    done.stored += 1;
                }
                Err(AccessCompileError::Refused(reason)) => {
                    tracing::debug!(task_id = %subject.task_id, %reason, "Task access backfill: left uncompiled");
                    done.refused += 1;
                    refused.push(subject.task_id);
                }
                Err(AccessCompileError::Store(e)) => return Err(e),
            }
        }
        Ok(())
    }
}

fn subject_of(row: dao::Uncompiled) -> AccessSubject {
    AccessSubject {
        task_id: row.task_id,
        workspace_id: row.workspace_id,
        owner_user_id: row.owner,
        run_as_user_id: row.run_as_user_id,
        loop_id: row.loop_id,
        parent_task_id: row.parent,
        public: row.visibility == "public",
    }
}

/// How many Tasks one backfill query reads.
pub const BACKFILL_BATCH: i64 = 500;

/// The session advisory lock one replica's backfill holds; any other
/// replica starting meanwhile skips its own.
const BACKFILL_LOCK: i64 = 0x7461_736b_6163_6373;

/// One Task's `tasks.access`, as [`TaskAccesses::stored`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Compiled(Box<TaskAccess>),
    /// NULL, or no such Task.
    Uncompiled,
    /// A value [`TaskAccess::from_stored`] refuses, with its reason.
    Unreadable(String),
}

/// The access a `tasks.access` read gives, as [`TaskAccesses::of_task`]
/// answers it.
pub(super) fn read(
    stored: Result<Option<serde_json::Value>, sqlx::Error>,
) -> Result<Option<TaskAccess>, StoreError> {
    stored
        .map_err(|e| StoreError::with_source("task access", e))?
        .map(|json| TaskAccess::from_stored(&json))
        .transpose()
        .map_err(|e| StoreError::new(format!("tasks.access: {e}")))
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "access_db_tests.rs"]
mod db_tests;
