//! The `output_*` columns of `task_turns`.

use chrono::{DateTime, Utc};
use serde_json::Value;

use moatless_core::change_feed;
use moatless_core::db::DbPool;
use moatless_types::task::TurnStatus;

use crate::inbox::InboxStatus;

/// The newest Turn of a Task that was asked for a result.
#[derive(Debug, Clone)]
pub(super) struct AskedTurn {
    pub turn_number: i32,
    pub status: String,
    pub output_schema: Value,
    pub output: Option<Value>,
    pub output_submitted_at: Option<DateTime<Utc>>,
    pub output_error: Option<String>,
    /// A later Turn started a fresh session, which has never seen the ask.
    pub context_cut: bool,
    /// A later Turn is running.
    pub later_open: bool,
}

/// `task_id`'s newest asked Turn, its row locked until `tx` ends so two
/// submissions cannot both be checked against one state.
pub(super) async fn lock_newest_asked(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
) -> Result<Option<AskedTurn>, sqlx::Error> {
    let locked = sqlx::query_scalar!(
        r#"SELECT turn_number FROM task_turns
            WHERE task_id = $1 AND output_schema IS NOT NULL
            ORDER BY turn_number DESC LIMIT 1
            FOR UPDATE"#,
        task_id,
    )
    .fetch_optional(&mut *tx)
    .await?;
    match locked {
        Some(_) => newest_asked(&mut *tx, task_id, None).await,
        None => Ok(None),
    }
}

/// The newest asked Turn, or the newest up to and including `through`.
pub(super) async fn newest_asked(
    db: impl sqlx::PgExecutor<'_>,
    task_id: &str,
    through: Option<i32>,
) -> Result<Option<AskedTurn>, sqlx::Error> {
    sqlx::query_as!(
        AskedTurn,
        r#"SELECT t.turn_number, t.status, t.output_schema AS "output_schema!",
                  t.output, t.output_submitted_at, t.output_error,
                  EXISTS (SELECT 1 FROM task_inbox i
                           WHERE i.task_id = t.task_id AND i.status = $2
                             AND i.turn_number > t.turn_number
                             AND (i.delivery_options ->> 'startFresh')::boolean
                  ) AS "context_cut!",
                  EXISTS (SELECT 1 FROM task_turns later
                           WHERE later.task_id = t.task_id
                             AND later.turn_number > t.turn_number
                             AND later.status = ANY($3)
                  ) AS "later_open!"
             FROM task_turns t
            WHERE t.task_id = $1 AND t.output_schema IS NOT NULL
              AND ($4::int IS NULL OR t.turn_number <= $4)
            ORDER BY t.turn_number DESC LIMIT 1"#,
        task_id,
        InboxStatus::Delivered.as_str(),
        &TurnStatus::OPEN_WIRE[..] as &[&str],
        through,
    )
    .fetch_optional(db)
    .await
}

/// Whether `task_id`'s newest asked Turn completed without its result, as
/// [`super::service::TurnOutputs::owed_at`] means it.
pub(crate) async fn owes_output(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
) -> Result<bool, sqlx::Error> {
    let asked = newest_asked(tx, task_id, None).await?;
    Ok(asked.is_some_and(|asked| {
        TurnStatus::parse(&asked.status) == Some(TurnStatus::Completed)
            && asked.output_submitted_at.is_none()
            && !asked.context_cut
    }))
}

/// Whether a message asking for a result waits for a Turn to take it.
pub(super) async fn ask_is_waiting(pool: &DbPool, task_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM task_inbox
                           WHERE task_id = $1 AND status = $2
                             AND delivery_options ? 'outputSchema') AS "waiting!""#,
        task_id,
        InboxStatus::Pending.as_str(),
    )
    .fetch_one(pool)
    .await
}

/// Store an accepted `value`, and tell the Task's readers.
pub(super) async fn record_output(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    turn_number: i32,
    value: &Value,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"UPDATE task_turns
              SET output = $3, output_submitted_at = $4, output_error = NULL
            WHERE task_id = $1 AND turn_number = $2"#,
        task_id,
        turn_number,
        value,
        at,
    )
    .execute(&mut *tx)
    .await?;
    change_feed::conversation::record_session_change(&mut *tx, task_id).await?;
    change_feed::listing::record_change(&mut *tx, task_id).await?;
    Ok(())
}

/// Store why the newest submission was refused. An accepted value stays.
pub(super) async fn record_refusal(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    turn_number: i32,
    refusal: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE task_turns SET output_error = $3 WHERE task_id = $1 AND turn_number = $2",
        task_id,
        turn_number,
        refusal,
    )
    .execute(&mut *tx)
    .await?;
    Ok(())
}
