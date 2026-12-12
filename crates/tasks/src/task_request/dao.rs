//! Task request persistence: the `task_requests` and `held_answers` rows and
//! the task events their cards are projected from. Callers check Task access
//! first; none of these rows carries a scope column.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::conversation::projector::Projector;
use crate::task_event::dao::latest_turn_event;
use moatless_core::db::DbPool;
use moatless_types::activity::{
    AnswerHeld, AnswerReleaseOutcome, AnswerReleased, TaskRequestAnswered, TaskRequestOutcome,
    TaskRequested,
};
use moatless_types::task::TaskSubType;

/// A `task_requests` row's `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskRequestStatus {
    Pending,
    /// Claimed by an approver creating its Task; see [`claim`].
    Approving,
    Approved,
    Declined,
}

moatless_types::string_enum_mapping!(TaskRequestStatus {
    Pending => "pending",
    Approving => "approving",
    Approved => "approved",
    Declined => "declined",
});

impl From<TaskRequestOutcome> for TaskRequestStatus {
    fn from(outcome: TaskRequestOutcome) -> Self {
        match outcome {
            TaskRequestOutcome::Approved => Self::Approved,
            TaskRequestOutcome::Declined => Self::Declined,
        }
    }
}

/// A `held_answers` row's `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldStatus {
    Held,
    Released,
    Withheld,
}

moatless_types::string_enum_mapping!(HeldStatus {
    Held => "held",
    Released => "released",
    Withheld => "withheld",
});

impl From<AnswerReleaseOutcome> for HeldStatus {
    fn from(outcome: AnswerReleaseOutcome) -> Self {
        match outcome {
            AnswerReleaseOutcome::Released => Self::Released,
            AnswerReleaseOutcome::Withheld => Self::Withheld,
        }
    }
}

/// One `task_requests` row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct RequestRow {
    pub request_id: Uuid,
    pub requester_task_id: String,
    pub workspace: String,
    pub message: String,
    pub reason: String,
    #[sqlx(try_from = "String")]
    pub status: TaskRequestStatus,
    pub answered_by: Option<String>,
    pub target_task_id: Option<String>,
    pub link_expires_at: Option<DateTime<Utc>>,
    pub link_ended_at: Option<DateTime<Utc>>,
}

impl RequestRow {
    /// The approved request's Task, while its link has not ended or expired.
    /// Says nothing of the requester, which the service checks.
    pub fn open_target(&self, now: DateTime<Utc>) -> Option<&str> {
        let open = self.status == TaskRequestStatus::Approved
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
    #[sqlx(try_from = "String")]
    pub status: HeldStatus,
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

/// How a person answered a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Approved, creating `task_id`; the approver holds the request's claim.
    Approved { task_id: String },
    /// Declined; the request is unanswered and not claimed by a live approval.
    Declined,
}

impl Answer {
    fn outcome(&self) -> TaskRequestOutcome {
        match self {
            Self::Approved { .. } => TaskRequestOutcome::Approved,
            Self::Declined => TaskRequestOutcome::Declined,
        }
    }

    fn task_id(&self) -> Option<&str> {
        match self {
            Self::Approved { task_id } => Some(task_id),
            Self::Declined => None,
        }
    }

    fn event(
        &self,
        row: &RequestRow,
        answered_by: &str,
        answered_by_login: &str,
    ) -> TaskRequestAnswered {
        TaskRequestAnswered {
            request_id: row.request_id.to_string(),
            outcome: self.outcome(),
            answered_by: answered_by.to_string(),
            answered_by_login: answered_by_login.to_string(),
            task_id: self.task_id().map(str::to_string),
        }
    }
}

/// Claim an unanswered request for an approval, so a second approver cannot
/// start a second Task. `false` when it was answered or is claimed.
///
/// A claim older than five minutes is unanswered again: its approval died
/// before recording, e.g. on a pod stopped mid-create. Without the expiry it
/// would keep the request unanswerable for good.
pub(crate) async fn claim(db: &DbPool, request_id: Uuid) -> Result<bool, sqlx::Error> {
    let claimed = sqlx::query(
        "UPDATE task_requests SET status = $2, claimed_at = now() \
          WHERE request_id = $1 \
            AND (status = $3 \
                 OR (status = $2 AND claimed_at < now() - interval '5 minutes'))",
    )
    .bind(request_id)
    .bind(TaskRequestStatus::Approving.as_str())
    .bind(TaskRequestStatus::Pending.as_str())
    .execute(db)
    .await?;
    Ok(claimed.rows_affected() == 1)
}

/// Return a claimed request to `pending`, after the Task could not be created.
pub(crate) async fn unclaim(db: &DbPool, request_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE task_requests SET status = $2, claimed_at = NULL \
          WHERE request_id = $1 AND status = $3",
    )
    .bind(request_id)
    .bind(TaskRequestStatus::Pending.as_str())
    .bind(TaskRequestStatus::Approving.as_str())
    .execute(db)
    .await
    .map(drop)
}

/// Record `answer`, given by `answered_by`, on the request and its
/// requester's thread. `false` when the request is no longer in the state
/// `answer` requires.
pub(crate) async fn record_answer(
    db: &DbPool,
    row: &RequestRow,
    answer: &Answer,
    answered_by: &str,
    answered_by_login: &str,
    link_hours: i64,
) -> Result<bool, sqlx::Error> {
    let answered = answer.event(row, answered_by, answered_by_login);
    let mut tx = db.begin().await?;
    let updated = sqlx::query(
        r#"UPDATE task_requests
              SET status = $2, answered_by = $3, answered_at = now(), target_task_id = $4,
                  link_expires_at = CASE WHEN $4::text IS NULL THEN NULL
                                         ELSE now() + make_interval(hours => $5) END
            WHERE request_id = $1
              AND CASE WHEN $6 THEN status = $7
                       ELSE status = $8
                            OR (status = $7
                                AND claimed_at < now() - interval '5 minutes') END"#,
    )
    .bind(row.request_id)
    .bind(TaskRequestStatus::from(answer.outcome()).as_str())
    .bind(&answered.answered_by)
    .bind(answer.task_id())
    .bind(i32::try_from(link_hours).unwrap_or(i32::MAX))
    .bind(matches!(answer, Answer::Approved { .. }))
    .bind(TaskRequestStatus::Approving.as_str())
    .bind(TaskRequestStatus::Pending.as_str())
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
        &answered,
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
            WHERE target_task_id = $1 AND status = $2
              AND link_ended_at IS NULL AND link_expires_at > now()
            ORDER BY created_at DESC
            LIMIT 1"#,
    )
    .bind(target_task_id)
    .bind(TaskRequestStatus::Approved.as_str())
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
            WHERE answer_id = $1 AND status = $4"#,
    )
    .bind(held.answer_id)
    .bind(HeldStatus::from(decided.outcome).as_str())
    .bind(&decided.decided_by)
    .bind(HeldStatus::Held.as_str())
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
