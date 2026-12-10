//! Task request persistence: the `task_requests` and `held_answers` rows and
//! the task events their cards are projected from. Callers check Task access
//! first; none of these rows carries a scope column.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::conversation::projector::Projector;
use crate::task_event::dao::latest_turn_event;
use moatless_core::db::DbPool;
use moatless_types::activity::{AnswerHeld, AnswerReleased, TaskRequestAnswered, TaskRequested};
use moatless_types::task::TaskSubType;

/// One `task_requests` row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct RequestRow {
    pub request_id: Uuid,
    pub requester_task_id: String,
    pub workspace: String,
    pub message: String,
    pub reason: String,
    pub status: String,
    pub answered_by: Option<String>,
    pub target_task_id: Option<String>,
    pub link_expires_at: Option<DateTime<Utc>>,
    pub link_ended_at: Option<DateTime<Utc>>,
}

impl RequestRow {
    /// The approved request's Task, while its link has not ended or expired.
    /// Says nothing of the requester, which the service checks.
    pub fn open_target(&self, now: DateTime<Utc>) -> Option<&str> {
        let open = self.status == "approved"
            && self.link_ended_at.is_none()
            && self.link_expires_at.is_some_and(|expires| expires > now);
        open.then_some(self.target_task_id.as_deref()).flatten()
    }
}

/// One `held_answers` row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct HeldRow {
    pub answer_id: Uuid,
    pub request_id: Uuid,
    pub target_task_id: String,
    pub text: String,
    pub status: String,
}

/// Store the request and its `TaskRequested` event on `asked`'s Task, in one
/// transaction so the card appears with the row.
pub(crate) async fn create(
    db: &DbPool,
    request_id: Uuid,
    requester_task_id: &str,
    asked: &TaskRequested,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query(
        r#"INSERT INTO task_requests
               (request_id, requester_task_id, workspace, message, reason, requested_by)
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(request_id)
    .bind(requester_task_id)
    .bind(&asked.workspace)
    .bind(&asked.message)
    .bind(&asked.reason)
    .bind(&asked.requested_by)
    .execute(&mut *tx)
    .await?;
    let event = latest_turn_event(
        &mut tx,
        requester_task_id,
        request_id.to_string(),
        TaskSubType::TaskRequested,
        asked,
    )
    .await?;
    crate::task_event::dao::insert_in(&mut tx, &event).await?;
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await
}

pub(crate) async fn find(db: &DbPool, request_id: Uuid) -> Result<Option<RequestRow>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT request_id, requester_task_id, workspace, message, reason,
                  status, answered_by, target_task_id, link_expires_at, link_ended_at
             FROM task_requests WHERE request_id = $1"#,
    )
    .bind(request_id)
    .fetch_optional(db)
    .await
}

/// The state [`record_answer`] requires.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Answering {
    /// The caller's own claim, from [`claim`].
    Claimed,
    /// Unanswered and not claimed by a live approval, as [`claim`] takes it.
    Unanswered,
}

/// Claim an unanswered request for an approval, so a second approver cannot
/// start a second Task. `false` when it was answered or is claimed.
///
/// A claim older than five minutes is unanswered again: its approval died
/// before recording, e.g. on a pod stopped mid-create. Without the expiry it
/// would keep the request unanswerable for good.
pub(crate) async fn claim(db: &DbPool, request_id: Uuid) -> Result<bool, sqlx::Error> {
    let claimed = sqlx::query(
        "UPDATE task_requests SET status = 'approving', claimed_at = now() \
          WHERE request_id = $1 \
            AND (status = 'pending' \
                 OR (status = 'approving' AND claimed_at < now() - interval '5 minutes'))",
    )
    .bind(request_id)
    .execute(db)
    .await?;
    Ok(claimed.rows_affected() == 1)
}

/// Return a claimed request to `pending`, after the Task could not be created.
pub(crate) async fn unclaim(db: &DbPool, request_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE task_requests SET status = 'pending', claimed_at = NULL \
          WHERE request_id = $1 AND status = 'approving'",
    )
    .bind(request_id)
    .execute(db)
    .await
    .map(drop)
}

/// Record `answered` on the request and its requester's thread. `false` when
/// the request is no longer in the state `answering` requires.
pub(crate) async fn record_answer(
    db: &DbPool,
    row: &RequestRow,
    answering: Answering,
    answered: &TaskRequestAnswered,
    link_hours: i64,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        r#"UPDATE task_requests
              SET status = $2, answered_by = $3, answered_at = now(), target_task_id = $4,
                  link_expires_at = CASE WHEN $4::text IS NULL THEN NULL
                                         ELSE now() + make_interval(hours => $5) END
            WHERE request_id = $1
              AND CASE WHEN $6 THEN status = 'approving'
                       ELSE status = 'pending'
                            OR (status = 'approving'
                                AND claimed_at < now() - interval '5 minutes') END"#,
    )
    .bind(row.request_id)
    .bind(answered.outcome.as_str())
    .bind(&answered.answered_by)
    .bind(&answered.task_id)
    .bind(i32::try_from(link_hours).unwrap_or(i32::MAX))
    .bind(matches!(answering, Answering::Claimed))
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Ok(false);
    }
    let event = latest_turn_event(
        &mut tx,
        &row.requester_task_id,
        derived_id("task_request_answered", row.request_id),
        TaskSubType::TaskRequestAnswered,
        answered,
    )
    .await?;
    crate::task_event::dao::insert_in(&mut tx, &event).await?;
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(true)
}

/// The newest request whose Task is `target_task_id` and whose link has not
/// ended or expired.
pub(crate) async fn open_for_target(
    db: &DbPool,
    target_task_id: &str,
) -> Result<Option<RequestRow>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT request_id, requester_task_id, workspace, message, reason,
                  status, answered_by, target_task_id, link_expires_at, link_ended_at
             FROM task_requests
            WHERE target_task_id = $1 AND status = 'approved'
              AND link_ended_at IS NULL AND link_expires_at > now()
            ORDER BY created_at DESC
            LIMIT 1"#,
    )
    .bind(target_task_id)
    .fetch_optional(db)
    .await
}

pub(crate) async fn end_link(db: &DbPool, request_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE task_requests SET link_ended_at = now() WHERE request_id = $1 AND link_ended_at IS NULL",
    )
    .bind(request_id)
    .execute(db)
    .await
    .map(drop)
}

/// Whether the Task is closed or settled, either of which ends a link it
/// requested.
pub(crate) async fn is_closed_or_settled(db: &DbPool, task_id: &str) -> Result<bool, sqlx::Error> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1")
        .bind(task_id)
        .fetch_optional(db)
        .await?;
    match status.as_deref() {
        None | Some("closed") => Ok(true),
        Some(_) => Ok(
            crate::task::settle_dao::settled_since(db, &[task_id.to_string()])
                .await?
                .contains_key(task_id),
        ),
    }
}

/// Hold `text` as `turn_number`'s answer on the request's Task. `false` when
/// that turn's answer is already held: completions are delivered at least
/// once.
pub(crate) async fn hold(
    db: &DbPool,
    held: &AnswerHeld,
    target_task_id: &str,
    text: &str,
) -> Result<bool, sqlx::Error> {
    let answer_id =
        Uuid::parse_str(&held.answer_id).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let request_id =
        Uuid::parse_str(&held.request_id).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let mut tx = db.begin().await?;
    let inserted = sqlx::query(
        r#"INSERT INTO held_answers (answer_id, request_id, target_task_id, turn_number, text)
           VALUES ($1, $2, $3, $4, $5)
           ON CONFLICT (target_task_id, turn_number) DO NOTHING"#,
    )
    .bind(answer_id)
    .bind(request_id)
    .bind(target_task_id)
    .bind(held.turn_number)
    .bind(text)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() != 1 {
        return Ok(false);
    }
    let event = latest_turn_event(
        &mut tx,
        target_task_id,
        held.answer_id.clone(),
        TaskSubType::AnswerHeld,
        held,
    )
    .await?;
    crate::task_event::dao::insert_in(&mut tx, &event).await?;
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(true)
}

pub(crate) async fn find_held(
    db: &DbPool,
    answer_id: Uuid,
) -> Result<Option<HeldRow>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT answer_id, request_id, target_task_id, text, status
             FROM held_answers WHERE answer_id = $1"#,
    )
    .bind(answer_id)
    .fetch_optional(db)
    .await
}

/// Record `decided` on a still-held answer, ending its request's link when
/// `decided.link_ended`. `false` when it was already decided.
pub(crate) async fn decide(
    db: &DbPool,
    held: &HeldRow,
    decided: &AnswerReleased,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        r#"UPDATE held_answers SET status = $2, decided_by = $3, decided_at = now()
            WHERE answer_id = $1 AND status = 'held'"#,
    )
    .bind(held.answer_id)
    .bind(decided.outcome.as_str())
    .bind(&decided.decided_by)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Ok(false);
    }
    if decided.link_ended {
        sqlx::query(
            "UPDATE task_requests SET link_ended_at = now() WHERE request_id = $1 AND link_ended_at IS NULL",
        )
        .bind(held.request_id)
        .execute(&mut *tx)
        .await?;
    }
    let event = latest_turn_event(
        &mut tx,
        &held.target_task_id,
        derived_id("answer_released", held.answer_id),
        TaskSubType::AnswerReleased,
        decided,
    )
    .await?;
    crate::task_event::dao::insert_in(&mut tx, &event).await?;
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(true)
}

fn derived_id(kind: &str, id: Uuid) -> String {
    let name = format!("{kind}:{id}");
    Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "dao_db_tests.rs"]
mod dao_db_tests;
