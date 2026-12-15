//! A Loop Task's agent failing turn after turn: the streak since its last
//! completed turn, stored in `loop_task_failures` so every replica reads the
//! same count.

use chrono::{DateTime, Utc};
use moatless_core::db::DbPool;

use super::loop_failures_dao;

/// An open Loop Task's failures since its last completed turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureStreak {
    pub task_id: String,
    pub loop_id: String,
    pub failures: i32,
    /// The most recent failure's error.
    pub last_error: String,
    pub first_failed_at: DateTime<Utc>,
    /// Messages no completed turn took: pending ones, and those delivered
    /// into a turn after the last completed one.
    pub unhandled: i64,
}

/// The failure streaks of Loop Tasks.
pub struct LoopFailures {
    db: DbPool,
}

impl LoopFailures {
    pub(crate) fn new(db: DbPool) -> Self {
        Self { db }
    }

    /// Count one failure of an open Loop Task's agent. `false` when the Task
    /// is closed or no Loop opened it, and nothing was counted.
    pub async fn record_failure(
        &self,
        task_id: &str,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        loop_failures_dao::count_failure(&self.db, task_id, error, now).await
    }

    /// End the Task's streak on a completed turn. `false` when it had none.
    pub async fn record_success(&self, task_id: &str) -> Result<bool, sqlx::Error> {
        loop_failures_dao::end_streak(&self.db, task_id).await
    }

    /// The streaks of open Tasks, longest first, at most `limit`.
    pub async fn open_streaks(&self, limit: u32) -> Result<Vec<FailureStreak>, sqlx::Error> {
        loop_failures_dao::open_streaks(&self.db, i64::from(limit)).await
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "loop_failures_db_tests.rs"]
mod loop_failures_db_tests;
