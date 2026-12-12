//! Action request persistence: the `action_requests` rows and the task
//! events their cards are projected from. Callers check Task access first;
//! the table carries no scope column.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::AssertSqlSafe;
use sqlx::types::Json;
use uuid::Uuid;

use super::events::ActionFinished;
use crate::conversation::projector::Projector;
use crate::task_event::dao::latest_turn_event;
use moatless_core::db::DbPool;
use moatless_types::action_notice::PostedNotice;
use moatless_types::activity::{ActionAnswered, ActionRequested};
use moatless_types::task::TaskSubType;

/// One `action_requests` row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct RequestRow {
    pub request_id: Uuid,
    pub requester_task_id: String,
    pub action: String,
    pub inputs: Json<Value>,
    pub reason: String,
    pub preview: Option<Json<Value>>,
    pub approval_hash: String,
    pub status: String,
    pub expires_at: DateTime<Utc>,
    pub answered_by_login: Option<String>,
    pub answered_via: Option<String>,
    pub invocation_id: Option<String>,
    pub result: Option<Json<Value>>,
    pub error: Option<String>,
    pub slack_connection: Option<String>,
    pub slack_channel: Option<String>,
    pub slack_ts: Option<String>,
}

impl RequestRow {
    /// The Slack message the request was posted as, if it was.
    pub fn posted(&self) -> Option<PostedNotice> {
        Some(PostedNotice {
            connection: self.slack_connection.clone()?,
            channel: self.slack_channel.clone()?,
            ts: self.slack_ts.clone()?,
        })
    }
}

const REQUEST_COLUMNS: &str = "request_id, requester_task_id, action, inputs, reason, preview, approval_hash, status, expires_at, answered_by_login, answered_via, \
     invocation_id, result, error, slack_connection, slack_channel, slack_ts";

/// What [`create_request`] stores beside the card's payload.
pub(crate) struct NewRequest<'a> {
    pub requested_by_loop: Option<&'a str>,
}

/// Store the request and its `ActionRequested` event on the requesting Task,
/// in one transaction so the card appears with the row.
pub(crate) async fn create_request(
    db: &DbPool,
    requester_task_id: &str,
    new: &NewRequest<'_>,
    asked: &ActionRequested,
) -> Result<(), sqlx::Error> {
    let request_id =
        Uuid::parse_str(&asked.request_id).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let mut tx = db.begin().await?;
    sqlx::query(
        r#"INSERT INTO action_requests
               (request_id, requester_task_id, action, inputs, reason, requested_by,
                requested_by_loop, preview, approval_hash, expires_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#,
    )
    .bind(request_id)
    .bind(requester_task_id)
    .bind(&asked.action)
    .bind(Json(&asked.inputs))
    .bind(&asked.reason)
    .bind(&asked.requested_by)
    .bind(new.requested_by_loop)
    .bind(asked.preview.as_ref().map(Json))
    .bind(&asked.approval_hash)
    .bind(asked.expires_at)
    .execute(&mut *tx)
    .await?;
    let event = latest_turn_event(
        &mut tx,
        requester_task_id,
        asked.request_id.clone(),
        TaskSubType::ActionRequested,
        asked,
    )
    .await?;
    crate::task_event::dao::insert_in(&mut tx, &event).await?;
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await
}

pub(crate) async fn find_request(
    db: &DbPool,
    request_id: Uuid,
) -> Result<Option<RequestRow>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {REQUEST_COLUMNS} FROM action_requests WHERE request_id = $1"
    )))
    .bind(request_id)
    .fetch_optional(db)
    .await
}

/// Record where the request was posted, unless it already was: a second
/// post's message stays unrecorded rather than orphaning the first.
pub(crate) async fn set_posted(
    db: &DbPool,
    request_id: Uuid,
    posted: &PostedNotice,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query!(
        r#"UPDATE action_requests
              SET slack_connection = $2, slack_channel = $3, slack_ts = $4
            WHERE request_id = $1 AND slack_ts IS NULL"#,
        request_id,
        posted.connection,
        posted.channel,
        posted.ts,
    )
    .execute(db)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// A request from `task_id` for the same Action and inputs that still waits
/// for an answer.
pub(crate) async fn pending_identical(
    db: &DbPool,
    task_id: &str,
    action: &str,
    inputs: &Value,
) -> Result<Option<RequestRow>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {REQUEST_COLUMNS} FROM action_requests \
          WHERE requester_task_id = $1 AND action = $2 \
            AND inputs = $3 AND status = 'pending' AND expires_at > now() \
          ORDER BY created_at DESC LIMIT 1"
    )))
    .bind(task_id)
    .bind(action)
    .bind(Json(inputs))
    .fetch_optional(db)
    .await
}

/// Record a decline or an expiry of a pending request. `false` when it was
/// no longer pending, or, for an expiry, not yet due.
pub(crate) async fn close_pending(
    db: &DbPool,
    row: &RequestRow,
    answered: &ActionAnswered,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        r#"UPDATE action_requests
              SET status = $2, answered_by = $3, answered_by_login = $4, answered_via = $5,
                  answered_at = now()
            WHERE request_id = $1 AND status = 'pending'
              AND ($2 <> 'expired' OR expires_at <= now())"#,
    )
    .bind(row.request_id)
    .bind(answered.outcome.as_str())
    .bind(&answered.answered_by)
    .bind(&answered.answered_by_login)
    .bind(&answered.surface)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Ok(false);
    }
    answer_event(&mut tx, row, answered).await?;
    tx.commit().await?;
    Ok(true)
}

/// Why [`start_run`] did not start the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotStarted {
    /// It was answered already, or expired.
    Closed,
    /// `concurrency` runs of the Action are in flight.
    Busy,
}

/// Record the approval of a pending, unexpired request and mark it running,
/// unless `concurrency` runs of the same Action already are.
pub(crate) async fn start_run(
    db: &DbPool,
    row: &RequestRow,
    concurrency: u32,
    answered: &ActionAnswered,
) -> Result<Result<(), NotStarted>, sqlx::Error> {
    let mut tx = db.begin().await?;
    // Serialises approvals of one Action, so two cannot both see a free slot.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("action:{}", row.action))
        .execute(&mut *tx)
        .await?;
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM action_requests \
          WHERE action = $1 AND status = 'running'",
    )
    .bind(&row.action)
    .fetch_one(&mut *tx)
    .await?;
    if running >= i64::from(concurrency) {
        return Ok(Err(NotStarted::Busy));
    }
    // Guarded here rather than by an earlier read: a decline or expiry takes
    // no advisory lock, so one could land in between and be overwritten.
    let updated = sqlx::query(
        r#"UPDATE action_requests
              SET status = 'running', answered_by = $2, answered_by_login = $3,
                  answered_via = $4, answered_at = now(), started_at = now()
            WHERE request_id = $1 AND status = 'pending' AND expires_at > now()"#,
    )
    .bind(row.request_id)
    .bind(&answered.answered_by)
    .bind(&answered.answered_by_login)
    .bind(&answered.surface)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Ok(Err(NotStarted::Closed));
    }
    answer_event(&mut tx, row, answered).await?;
    tx.commit().await?;
    Ok(Ok(()))
}

async fn answer_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    row: &RequestRow,
    answered: &ActionAnswered,
) -> Result<(), sqlx::Error> {
    let event = latest_turn_event(
        tx,
        &row.requester_task_id,
        derived_id("action_answered", row.request_id),
        TaskSubType::ActionAnswered,
        answered,
    )
    .await?;
    crate::task_event::dao::insert_in(tx, &event).await?;
    Projector.on_task_event(tx, &event).await?;
    Ok(())
}

/// Record a running request's result. `false` when it was not running.
pub(crate) async fn finish(
    db: &DbPool,
    row: &RequestRow,
    finished: &ActionFinished,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        r#"UPDATE action_requests
              SET status = $2, finished_at = now(), invocation_id = $3, result = $4, error = $5
            WHERE request_id = $1 AND status = 'running'"#,
    )
    .bind(row.request_id)
    .bind(finished.outcome.as_str())
    .bind(&finished.invocation_id)
    .bind(finished.result.as_ref().map(Json))
    .bind(&finished.error)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Ok(false);
    }
    let event = latest_turn_event(
        &mut tx,
        &row.requester_task_id,
        derived_id("action_finished", row.request_id),
        TaskSubType::ActionFinished,
        finished,
    )
    .await?;
    crate::task_event::dao::insert_in(&mut tx, &event).await?;
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(true)
}

/// Pending requests past their expiry, oldest first, at most `limit`.
pub(crate) async fn due_expiries(db: &DbPool, limit: i64) -> Result<Vec<RequestRow>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {REQUEST_COLUMNS} FROM action_requests \
          WHERE status = 'pending' AND expires_at <= now() \
          ORDER BY expires_at LIMIT $1"
    )))
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Requests running for longer than `secs`: their run outlived any executor
/// timeout, so the replica running it stopped.
pub(crate) async fn stale_runs(
    db: &DbPool,
    secs: i64,
    limit: i64,
) -> Result<Vec<RequestRow>, sqlx::Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {REQUEST_COLUMNS} FROM action_requests \
          WHERE status = 'running' AND started_at < now() - make_interval(secs => $1) \
          ORDER BY started_at LIMIT $2"
    )))
    .bind(f64::from(i32::try_from(secs).unwrap_or(i32::MAX)))
    .bind(limit)
    .fetch_all(db)
    .await
}

fn derived_id(kind: &str, id: Uuid) -> String {
    let name = format!("{kind}:{id}");
    Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
}
