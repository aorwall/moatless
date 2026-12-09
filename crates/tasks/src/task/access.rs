//! Each Task's Task access, stored in `tasks.access`.
//!
//! `TaskCreationService::create` compiles it through [`AccessCompiler`],
//! [`TaskAccesses::backfill`] again for each open Task at every backend
//! start, and the gates read it back through [`TaskAccesses`].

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

/// What one [`TaskAccesses::backfill`] run wrote, counted in Tasks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Backfilled {
    /// Compiled where none was stored.
    pub stored: usize,
    /// Compiled to a value other than the stored one, or one that did not
    /// read.
    pub changed: usize,
    /// Open Tasks refused now, whose stored access was cleared to NULL.
    pub cleared: usize,
    /// Refused in the last pass, so left with no access or, closed, the
    /// one they had.
    pub refused: usize,
}

impl Backfilled {
    fn written(&self) -> usize {
        self.stored + self.changed + self.cleared
    }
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
        let subject = dao::subject(&self.pool, task_id)
            .await
            .map_err(|e| StoreError::with_source("task access", e))?;
        if let Some(subject) = subject {
            self.recompile(compiler, subject, &mut Backfilled::default())
                .await?;
        }
        self.stored(task_id).await
    }

    /// The stored access of the Task that founded the Sandbox `sandbox_id`,
    /// whose access every Task joining it runs under. A Sandbox is created
    /// under its founding Task's id (`TaskDao::insert_task`), so this is that
    /// Task's row, whoever has left the Sandbox since.
    pub async fn of_sandbox(&self, sandbox_id: &str) -> Result<Option<TaskAccess>, StoreError> {
        self.of_task(sandbox_id).await
    }

    /// Compile every open Task's access again, and each closed one's that
    /// is NULL or does not read; `None` when another replica holds the lock.
    ///
    /// Open Tasks go first, each status oldest first so a parent compiles
    /// before its children; a closed one can still be a parent.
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
        let done = self.backfill_passes(compiler).await;
        // Dropping the connection would also release it, but only once the
        // pool closes the connection, not when it takes it back.
        let unlocked = dao::unlock_backfill(&mut lock, BACKFILL_LOCK).await;
        if let Err(error) = unlocked {
            tracing::warn!(%error, "Could not release the Task access backfill lock");
            lock.close_on_drop();
        }
        done.map(Some)
    }

    /// Passes until one refuses nothing or its closed half writes nothing:
    /// an open child refuses until its closed parent, compiled after it, has
    /// access, so each switch in an ancestry takes a pass.
    async fn backfill_passes(
        &self,
        compiler: &dyn AccessCompiler,
    ) -> Result<Backfilled, StoreError> {
        let mut done = Backfilled::default();
        loop {
            let mut pass = Backfilled::default();
            self.backfill_status(compiler, false, &mut pass).await?;
            let open = pass.written();
            self.backfill_status(compiler, true, &mut pass).await?;
            done.stored += pass.stored;
            done.changed += pass.changed;
            done.cleared += pass.cleared;
            done.refused = pass.refused;
            if pass.written() == open || pass.refused == 0 {
                return Ok(done);
            }
        }
    }

    async fn backfill_status(
        &self,
        compiler: &dyn AccessCompiler,
        closed: bool,
        done: &mut Backfilled,
    ) -> Result<(), StoreError> {
        let mut after = None;
        loop {
            let rows = dao::subjects_after(&self.pool, closed, after.as_ref(), BACKFILL_BATCH)
                .await
                .map_err(|e| StoreError::with_source("task access", e))?;
            let Some(last) = rows.last() else {
                return Ok(());
            };
            after = Some((last.created_at.clone(), last.task_id.clone()));
            for row in rows {
                let readable = row
                    .access
                    .as_ref()
                    .is_some_and(|json| TaskAccess::from_stored(json).is_ok());
                if !(closed && readable) {
                    self.recompile(compiler, row, done).await?;
                }
            }
        }
    }

    /// Compile `row` again and write the result where it differs from the
    /// stored value. A refused open Task is cleared to NULL, so it reads as
    /// unresolved; a refused closed one keeps its value.
    async fn recompile(
        &self,
        compiler: &dyn AccessCompiler,
        row: dao::Subject,
        done: &mut Backfilled,
    ) -> Result<(), StoreError> {
        let store = |e| StoreError::with_source("task access", e);
        let current = row.access.clone();
        let closed = row.closed;
        let subject = subject_of(row);
        let task_id = &subject.task_id;
        match compiler.compile(&subject).await {
            Ok(compiled) => {
                let unchanged = current
                    .as_ref()
                    .and_then(|json| TaskAccess::from_stored(json).ok())
                    .is_some_and(|stored| stored == compiled.access);
                if unchanged {
                    return Ok(());
                }
                let access = compiled.access.to_stored();
                if dao::replace_access(&self.pool, task_id, current.as_ref(), Some(&access))
                    .await
                    .map_err(store)?
                {
                    match current {
                        None => done.stored += 1,
                        Some(_) => done.changed += 1,
                    }
                }
            }
            Err(AccessCompileError::Refused(reason)) => {
                done.refused += 1;
                match current {
                    Some(current) if !closed => {
                        if dao::replace_access(&self.pool, task_id, Some(&current), None)
                            .await
                            .map_err(store)?
                        {
                            tracing::warn!(%task_id, %reason, "Task access refused at recompile; cleared the open Task's stored access");
                            done.cleared += 1;
                        }
                    }
                    Some(_) => {
                        tracing::warn!(%task_id, %reason, "Task access backfill: an unreadable stored access did not compile again");
                    }
                    None => {
                        tracing::debug!(%task_id, %reason, "Task access backfill: left uncompiled");
                    }
                }
            }
            Err(AccessCompileError::Store(e)) => return Err(e),
        }
        Ok(())
    }
}

fn subject_of(row: dao::Subject) -> AccessSubject {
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
