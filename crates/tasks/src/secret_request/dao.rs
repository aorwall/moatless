//! Secret request persistence: the two task events and their activities.
//! Callers check Task access first; neither event carries a scope column.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::conversation::projector::Projector;
use crate::task_event::dao::latest_turn_event;
use moatless_core::db::DbPool;
use moatless_types::activity::{ActivityKind, SecretRequestAnswered, SecretRequested};
use moatless_types::task::{TaskStatus, TaskSubType};

/// Store `asked` as its task event and project its activity, in one
/// transaction so the card appears with the event.
pub(crate) async fn create(
    db: &DbPool,
    task_id: &str,
    asked: &SecretRequested,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let event = latest_turn_event(
        &mut tx,
        task_id,
        asked.request_id.clone(),
        TaskSubType::SecretRequested,
        asked,
    )
    .await?;
    crate::task_event::dao::insert_in(&mut tx, &event).await?;
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await
}

/// The request whose `SecretRequested` activity is `activity_id` on `task_id`,
/// and whether it has been answered.
pub(crate) async fn find(
    db: &DbPool,
    task_id: &str,
    activity_id: Uuid,
) -> Result<Option<(SecretRequested, bool)>, sqlx::Error> {
    let payload: Option<serde_json::Value> = sqlx::query_scalar(
        r#"SELECT payload FROM conversation_activities
            WHERE activity_id = $1 AND task_id = $2 AND kind = $3"#,
    )
    .bind(activity_id)
    .bind(task_id)
    .bind(ActivityKind::SecretRequested.as_str())
    .fetch_optional(db)
    .await?;
    let Some(asked) = payload.and_then(|p| serde_json::from_value::<SecretRequested>(p).ok())
    else {
        return Ok(None);
    };
    let answered: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM task_events WHERE event_id = $1)")
            .bind(answered_event_id(&asked.request_id))
            .fetch_one(db)
            .await?;
    Ok(Some((asked, answered)))
}

/// Store `answered` and project its activity. `false` when the request already
/// had an answer: the event id is derived from the request id, so a second
/// answer conflicts rather than adding a row.
pub(crate) async fn record_answer(
    db: &DbPool,
    task_id: &str,
    answered: &SecretRequestAnswered,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let event = latest_turn_event(
        &mut tx,
        task_id,
        answered_event_id(&answered.request_id),
        TaskSubType::SecretRequestAnswered,
        answered,
    )
    .await?;
    if !crate::task_event::dao::insert_in(&mut tx, &event).await? {
        return Ok(false);
    }
    Projector.on_task_event(&mut tx, &event).await?;
    tx.commit().await?;
    Ok(true)
}

/// Whether `task_id` is open, held so until `conn`'s transaction ends: a close
/// updates the Task row, so it waits, then deletes what the transaction saved.
/// `None` when there is no such Task.
pub(crate) async fn hold_open(
    conn: &mut PgConnection,
    task_id: &str,
) -> Result<Option<bool>, sqlx::Error> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1 FOR SHARE")
            .bind(task_id)
            .fetch_optional(conn)
            .await?;
    Ok(status.map(|status| status != TaskStatus::Closed.as_str()))
}

fn answered_event_id(request_id: &str) -> String {
    let name = format!("secret_request_answered:{request_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
}
