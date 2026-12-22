//! Taking a Turn's result, and saying where one stands.

use std::sync::Arc;

use chrono::Utc;
use serde_json::Value;

use moatless_api_schemas::task::{TurnOutput, TurnOutputStatus};
use moatless_core::db::DbPool;
use moatless_types::access_control::ScopeContext;
use moatless_types::task::TurnStatus;

use super::dao::{self, AskedTurn};
use super::error::TurnOutputError;
use super::schema;
use crate::task::operations::TaskCommands;

/// The results Turns were asked for, over the Task store that says who may
/// read and change one.
pub struct TurnOutputs {
    db: DbPool,
    tasks: Arc<TaskCommands>,
}

impl TurnOutputs {
    pub(crate) fn new(db: DbPool, tasks: Arc<TaskCommands>) -> Self {
        Self { db, tasks }
    }

    /// Check `value` against the schema of the Turn that asked for it, and
    /// store it there. That Turn is the newest asked one: while it runs a new
    /// value replaces the last, and once it completes without a value a later
    /// Turn in the same session may still submit it.
    pub async fn submit(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
        value: &Value,
    ) -> Result<TurnOutput, TurnOutputError> {
        let task = self
            .tasks
            .find_by_id(task_id, ctx)
            .await?
            .filter(|task| ctx.can_write(&task.scoped_resource(), Some(task.visibility)))
            .ok_or_else(|| TurnOutputError::TaskNotFound(task_id.to_string()))?;
        let task_id = task.task_id.as_str();

        let mut tx = self.db.begin().await?;
        let asked = dao::lock_newest_asked(&mut tx, task_id)
            .await?
            .ok_or(TurnOutputError::NotAsked)?;
        takes_output(&asked)?;
        let turn_number = asked.turn_number;
        // Off the request workers: a large schema and value take a while.
        let checked = {
            let (schema, value) = (asked.output_schema, value.clone());
            tokio::task::spawn_blocking(move || schema::check_value(&schema, &value)).await?
        };
        if let Err(refusal) = checked {
            let refusal = refusal.to_string();
            dao::record_refusal(&mut tx, task_id, turn_number, &refusal).await?;
            tx.commit().await?;
            tracing::info!(task_id, turn_number, "Turn output refused");
            return Err(TurnOutputError::Refused(refusal));
        }
        let at = Utc::now();
        dao::record_output(&mut tx, task_id, turn_number, value, at).await?;
        tx.commit().await?;
        tracing::info!(task_id, turn_number, "Turn output submitted");
        Ok(TurnOutput {
            turn_number: Some(turn_number),
            status: TurnOutputStatus::Submitted,
            value: Some(value.clone()),
            submitted_at: Some(at),
            refusal: None,
        })
    }

    /// Where the newest result asked of `task_id` stands, `None` when none was
    /// asked.
    pub async fn latest_for(
        &self,
        ctx: &ScopeContext,
        task_id: &str,
    ) -> Result<Option<TurnOutput>, TurnOutputError> {
        let task = self
            .tasks
            .find_by_id(task_id, ctx)
            .await?
            .ok_or_else(|| TurnOutputError::TaskNotFound(task_id.to_string()))?;
        Ok(self.latest(&task.task_id).await?)
    }

    /// [`Self::latest_for`] for a caller that reads for the platform.
    pub async fn latest(&self, task_id: &str) -> Result<Option<TurnOutput>, sqlx::Error> {
        if dao::ask_is_waiting(&self.db, task_id).await? {
            return Ok(Some(TurnOutput {
                turn_number: None,
                status: TurnOutputStatus::Pending,
                value: None,
                submitted_at: None,
                refusal: None,
            }));
        }
        Ok(dao::newest_asked(&self.db, task_id, None)
            .await?
            .map(reported))
    }

    /// What `task_id` owed when Turn `through` completed, `None` when nothing:
    /// its newest completed asked Turn up to that one, unless a fresh session
    /// has since dropped the ask.
    pub async fn owed_at(
        &self,
        task_id: &str,
        through: Option<i32>,
    ) -> Result<Option<OwedOutput>, sqlx::Error> {
        let asked = dao::newest_asked(&self.db, task_id, through).await?;
        Ok(asked.and_then(|asked| {
            let completed = TurnStatus::parse(&asked.status) == Some(TurnStatus::Completed);
            let submitted = asked.output_submitted_at.is_some();
            (completed && (submitted || !asked.context_cut)).then_some(OwedOutput {
                turn_number: asked.turn_number,
                submitted,
                refusal: asked.output_error,
            })
        }))
    }
}

/// The result a completed Turn owed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwedOutput {
    /// The Turn that was asked, which an unasked Turn may have followed.
    pub turn_number: i32,
    pub submitted: bool,
    /// Why the newest submission was refused.
    pub refusal: Option<String>,
}

/// Whether `asked` still takes a value.
fn takes_output(asked: &AskedTurn) -> Result<(), TurnOutputError> {
    match TurnStatus::parse(&asked.status) {
        Some(status) if status.is_open() => Ok(()),
        Some(TurnStatus::Completed) if asked.context_cut => Err(TurnOutputError::NotAsked),
        Some(TurnStatus::Completed) if asked.output_submitted_at.is_some() => {
            Err(TurnOutputError::AlreadySubmitted(asked.turn_number))
        }
        Some(TurnStatus::Completed) => Ok(()),
        _ => Err(TurnOutputError::NotAsked),
    }
}

fn reported(asked: AskedTurn) -> TurnOutput {
    let running = TurnStatus::parse(&asked.status).is_some_and(TurnStatus::is_open);
    let status = if asked.output_submitted_at.is_some() {
        TurnOutputStatus::Submitted
    } else if running || (asked.later_open && takes_output(&asked).is_ok()) {
        TurnOutputStatus::Pending
    } else {
        TurnOutputStatus::Missing
    };
    TurnOutput {
        turn_number: Some(asked.turn_number),
        status,
        value: asked.output,
        submitted_at: asked.output_submitted_at,
        refusal: asked.output_error,
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "service_db_tests.rs"]
mod service_db_tests;
