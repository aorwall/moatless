//! An agent's own settle, recorded on `tasks.agent_settle_turn` and applied in
//! the transaction that ends that turn, so no restart falls between the two.

use chrono::{DateTime, Utc};

use moatless_core::change_feed::listing;
use moatless_core::db::DbPool;
use moatless_types::activity::{ActivityKind, ActivityStatus, PLAN_TOOL, QUESTION_TOOL};
use moatless_types::task::{TaskRelationType, TaskStatus, TurnStatus};

use super::settle_dao::{auto_settle_in, followers_kept_open};
use crate::inbox::InboxStatus;
use crate::task_request::dao::{HeldStatus, TaskRequestStatus};
use crate::task_turn::models::completed_normally;

/// What keeps a Task open although its agent asked to settle it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SettleHold {
    #[error("its last turn did not finish normally")]
    LastTurn,
    #[error("a `moat cmd` command is running")]
    Command,
    #[error("a message is waiting for its turn")]
    Message,
    #[error("a question or plan is waiting for an answer")]
    Question,
    #[error("a request is waiting for a person")]
    Request,
    #[error("the result its output schema asks for is not submitted")]
    Output,
}

/// What [`super::dao::TaskDao::request_agent_settle`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSettle {
    /// Recorded: the end of the running turn settles the Task.
    AtTurnEnd {
        /// Followers whose pin, opt-out, snooze or own unsettle keeps it open.
        kept_open_for: i64,
    },
    /// No turn was running, so it is settled now.
    Settled {
        kept_open_for: i64,
    },
    Held(SettleHold),
    Closed,
}

/// See [`super::dao::TaskDao::request_agent_settle`].
pub(crate) async fn request(
    pool: &DbPool,
    task_id: &str,
    at: DateTime<Utc>,
) -> Result<AgentSettle, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Locked before the turn is read: the write that ends a turn takes this row
    // too, so it either shows here as ended or finds the request.
    let status: String =
        sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1 FOR UPDATE")
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
    if status == TaskStatus::Closed.as_str() {
        return Ok(AgentSettle::Closed);
    }
    let newest: Option<(i32, String)> = sqlx::query_as(
        "SELECT turn_number, status FROM task_turns WHERE task_id = $1 \
         ORDER BY turn_number DESC LIMIT 1",
    )
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?;
    let running = newest
        .as_ref()
        .is_some_and(|(_, status)| TurnStatus::OPEN_WIRE.contains(&status.as_str()));
    if !running && let Some(hold) = idle_hold(&mut tx, task_id, newest.as_ref()).await? {
        return Ok(AgentSettle::Held(hold));
    }
    let turn_number = newest.map_or(0, |(turn_number, _)| turn_number);
    sqlx::query("UPDATE tasks SET agent_settle_turn = $2 WHERE task_id = $1")
        .bind(task_id)
        .bind(turn_number)
        .execute(&mut *tx)
        .await?;
    let kept_open_for = followers_kept_open(&mut tx, task_id, at).await?;
    if !running && auto_settle_in(&mut tx, task_id, at, at).await? {
        listing::record_change(&mut tx, task_id).await?;
    }
    tx.commit().await?;
    Ok(if running {
        AgentSettle::AtTurnEnd { kept_open_for }
    } else {
        AgentSettle::Settled { kept_open_for }
    })
}

/// Settle `task_id` when its agent asked for that during `turn_number`, which
/// this transaction ends, or drop the request when the turn did not end
/// `normally` or something still waits for a turn or a person. True when it
/// settled something, whose listing change the caller records last.
pub(crate) async fn end_turn(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    turn_number: i32,
    normally: bool,
    at: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    // `auto_settled_at` is set once applied, so a redelivered end skips it.
    let asked: Option<String> = sqlx::query_scalar(
        "SELECT task_id FROM tasks WHERE task_id = $1 AND agent_settle_turn = $2 \
            AND auto_settled_at IS NULL FOR UPDATE",
    )
    .bind(task_id)
    .bind(turn_number)
    .fetch_optional(&mut *tx)
    .await?;
    if asked.is_none() {
        return Ok(false);
    }
    let hold = if normally {
        hold(tx, task_id).await?
    } else {
        None
    };
    if normally && hold.is_none() {
        let moved = auto_settle_in(tx, task_id, at, at).await?;
        tracing::info!(task_id, turn_number, "Task settled by its agent");
        return Ok(moved);
    }
    sqlx::query("UPDATE tasks SET agent_settle_turn = NULL WHERE task_id = $1")
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    tracing::info!(
        task_id,
        turn_number,
        ?hold,
        "Agent's settle dropped at turn end"
    );
    Ok(false)
}

/// What keeps a Task with no turn running open: how its `newest` turn ended,
/// a command that will wake it, or anything [`hold`] names.
async fn idle_hold(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    newest: Option<&(i32, String)>,
) -> Result<Option<SettleHold>, sqlx::Error> {
    if let Some((turn_number, status)) = newest {
        // Read from the events: `task_turns` keeps no trace of the commands a
        // completed turn left, which may have exited with nobody reading them.
        let completions: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT payload FROM task_events \
              WHERE task_id = $1 AND turn_number = $2 AND sub_type = $3",
        )
        .bind(task_id)
        .bind(turn_number)
        .bind(TurnStatus::Completed.as_str())
        .fetch_all(&mut *tx)
        .await?;
        if status != TurnStatus::Completed.as_str() || !completions.iter().all(completed_normally) {
            return Ok(Some(SettleHold::LastTurn));
        }
    }
    let command: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM task_running_commands \
                         WHERE task_id = $1 AND running > 0)",
    )
    .bind(task_id)
    .fetch_one(&mut *tx)
    .await?;
    if command {
        return Ok(Some(SettleHold::Command));
    }
    hold(tx, task_id).await
}

async fn hold(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
) -> Result<Option<SettleHold>, sqlx::Error> {
    // An open link counts as a request: every answer of a requested Task is
    // held for a person, and only after the turn's end commits.
    let (message, question, request): (bool, bool, bool) = sqlx::query_as(
        r#"SELECT
               EXISTS (SELECT 1 FROM task_inbox
                        WHERE task_id = $1 AND status = $11),
               EXISTS (SELECT 1 FROM conversation_activities raised
                        WHERE raised.task_id = $1
                          AND raised.parent_tool_use_id IS NULL
                          AND raised.kind = $2
                          AND raised.status = $12
                          AND raised.summary IN ($3, $4)
                          AND raised.message_uuid = (
                                SELECT newest.message_uuid
                                  FROM conversation_activities newest
                                 WHERE newest.task_id = $1
                                   AND newest.parent_tool_use_id IS NULL
                                   AND newest.kind = $2
                                 ORDER BY newest.position DESC
                                 LIMIT 1)),
               EXISTS (SELECT 1 FROM task_requests
                        WHERE requester_task_id = $1 AND status IN ($5, $6))
               OR EXISTS (SELECT 1 FROM task_requests
                           WHERE target_task_id = $1 AND status = $7
                             AND link_ended_at IS NULL AND link_expires_at > now())
               OR EXISTS (SELECT 1 FROM held_answers
                           WHERE target_task_id = $1 AND status = $8)
               OR EXISTS (SELECT 1 FROM action_requests
                           WHERE requester_task_id = $1
                             AND answered_at IS NULL AND expires_at > now())
               OR EXISTS (SELECT 1 FROM conversation_activities asked
                           WHERE asked.task_id = $1 AND asked.kind = $9
                             AND NOT EXISTS (
                                   SELECT 1 FROM conversation_activities answered
                                    WHERE answered.task_id = $1
                                      AND answered.kind = $10
                                      AND answered.payload ->> 'requestId'
                                          = asked.payload ->> 'requestId'))"#,
    )
    .bind(task_id)
    .bind(ActivityKind::ToolCall.as_str())
    .bind(QUESTION_TOOL)
    .bind(PLAN_TOOL)
    .bind(TaskRequestStatus::Pending.as_str())
    .bind(TaskRequestStatus::Approving.as_str())
    .bind(TaskRequestStatus::Approved.as_str())
    .bind(HeldStatus::Held.as_str())
    .bind(ActivityKind::SecretRequested.as_str())
    .bind(ActivityKind::SecretRequestAnswered.as_str())
    .bind(InboxStatus::Pending.as_str())
    .bind(ActivityStatus::InProgress.as_str())
    .fetch_one(&mut *tx)
    .await?;
    if message {
        return Ok(Some(SettleHold::Message));
    }
    if question {
        return Ok(Some(SettleHold::Question));
    }
    if request {
        return Ok(Some(SettleHold::Request));
    }
    let owes = crate::turn_output::dao::owes_output(tx, task_id).await?;
    Ok(owes.then_some(SettleHold::Output))
}

/// See [`super::dao::TaskDao::is_created_under`].
pub(crate) async fn is_created_under(
    pool: &DbPool,
    task_id: &str,
    ancestor: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "WITH RECURSIVE up(task_id) AS (
             SELECT $1::text
             UNION
             SELECT r.to_task_id FROM task_relations r
               JOIN up ON r.from_task_id = up.task_id
              WHERE r.relation_type = $3
         )
         SELECT EXISTS (SELECT 1 FROM up WHERE task_id = $2)",
    )
    .bind(task_id)
    .bind(ancestor)
    .bind(TaskRelationType::CreatedBy.as_str())
    .fetch_one(pool)
    .await
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "agent_settle_db_tests.rs"]
mod agent_settle_db_tests;
