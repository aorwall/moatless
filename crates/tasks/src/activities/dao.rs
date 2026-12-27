//! Every read of `conversation_activities`, as the `Activity` rows the read
//! model serves. The Projector writes them (`conversation::dao`).

use chrono::{DateTime, Utc};
use moatless_types::activity::{ActivityKind, ActivityStatus};
use serde_json::Value;
use sqlx::{Row, postgres::PgRow};

use moatless_core::db::DbPool;

use crate::inbox::models::InboxStatus;
pub(crate) use moatless_types::activity::Activity;
/// The kinds this build can decode, as SQL. A row with an unlisted kind is
/// skipped rather than failing the whole read. Must list every `ActivityKind`,
/// checked by `every_known_kind_is_readable`.
macro_rules! known_kinds {
    () => {
        "kind IN ('tool_call', 'thinking', 'sandbox_status', 'sandbox_warning', \
          'sandbox_error', 'user_input_requested', 'user_input_resolved', \
          'plan_updated', 'context_window_updated', 'agent_switched', \
          'compaction', 'artifact_shown', 'secret_requested', 'secret_request_answered', \
          'approval_requested', 'approval_resolved', 'task_requested', \
          'task_request_answered', 'answer_held', 'answer_released', \
          'prompt_suggested', 'action_requested', 'action_answered', 'action_finished')"
    };
}

/// `payload` with the call's output put back: a settled call keeps it in
/// `result` and `typed_result`, one settled before those columns in `payload`.
macro_rules! with_output {
    () => {
        "payload \
           || CASE WHEN result IS NULL THEN '{}'::jsonb \
                   ELSE jsonb_build_object('result', result) END \
           || CASE WHEN typed_result IS NULL THEN '{}'::jsonb \
                   ELSE jsonb_build_object('typedResult', typed_result) END"
    };
}

/// The columns every read of this table selects, in one place so queries cannot
/// drift into different row shapes. `$payload` is [`with_output`] or the
/// payload without it.
macro_rules! select_activities {
    ($payload:expr, $predicate:literal) => {
        concat!(
            "SELECT activity_id::text AS activity_id, task_id, position, ordinal, ",
            "message_uuid::text AS message_uuid, parent_tool_use_id AS parent_uuid, ",
            "kind, status, tool_use_id, summary, ",
            $payload,
            " AS payload, detail, is_error, created_at, xmin::text AS version ",
            "FROM conversation_activities WHERE ",
            known_kinds!(),
            " AND ",
            $predicate
        )
    };
}

macro_rules! read_activities {
    ($predicate:literal) => {
        select_activities!(with_output!(), $predicate)
    };
}

/// Every activity of a Task's own conversation, in stream order. Subagent
/// activities are excluded — assembled on demand behind the `Agent` call that
/// spawned them, and they outnumber the rows that render.
pub(crate) async fn for_task(pool: &DbPool, task_id: &str) -> Result<Vec<Activity>, sqlx::Error> {
    sqlx::query_as::<_, StoredActivity>(read_activities!(
        "task_id = $1 AND parent_tool_use_id IS NULL ORDER BY position, ordinal, activity_id"
    ))
    .bind(task_id)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(|row| row.0).collect())
}

/// A Task's own activities from a point in time onwards (`None` = from the
/// start). A time window, not named Messages: a tool-only turn has no Message
/// to be named by, yet its calls must show.
pub(crate) async fn for_task_since(
    pool: &DbPool,
    task_id: &str,
    since: Option<DateTime<Utc>>,
) -> Result<Vec<Activity>, sqlx::Error> {
    sqlx::query_as::<_, StoredActivity>(read_activities!(
        "task_id = $1 AND parent_tool_use_id IS NULL \
         AND ($2::timestamptz IS NULL OR created_at >= $2) \
         ORDER BY position, ordinal, activity_id"
    ))
    .bind(task_id)
    .bind(since)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(|row| row.0).collect())
}

/// [`for_task_since`] without any call's output, each row with the version
/// [`outputs`] answers against. A transcript window's outputs are most of its
/// bytes, and the same on every re-read of a live thread.
pub(crate) async fn for_task_since_without_output(
    pool: &DbPool,
    task_id: &str,
    since: Option<DateTime<Utc>>,
) -> Result<Vec<(Activity, String)>, sqlx::Error> {
    sqlx::query_as::<_, VersionedActivity>(select_activities!(
        "payload - 'result' - 'typedResult'",
        "task_id = $1 AND parent_tool_use_id IS NULL \
         AND ($2::timestamptz IS NULL OR created_at >= $2) \
         ORDER BY position, ordinal, activity_id"
    ))
    .bind(task_id)
    .bind(since)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(|row| (row.0, row.1)).collect())
}

/// One call's output, as of the row version it was read at.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredOutput {
    pub(crate) activity_id: String,
    /// `xmin`: any write to the row moves it.
    pub(crate) version: String,
    pub(crate) result: Option<Value>,
    pub(crate) typed_result: Option<Value>,
}

/// The outputs of the named activities, by primary key.
pub(crate) async fn outputs(
    pool: &DbPool,
    task_id: &str,
    activity_ids: &[String],
) -> Result<Vec<StoredOutput>, sqlx::Error> {
    if activity_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        r#"SELECT activity_id::text AS activity_id, xmin::text AS version,
                  COALESCE(result, payload -> 'result') AS result,
                  COALESCE(typed_result, payload -> 'typedResult') AS typed_result
             FROM conversation_activities
            WHERE task_id = $1 AND activity_id = ANY($2::text[]::uuid[])"#,
    )
    .bind(task_id)
    .bind(activity_ids)
    .fetch_all(pool)
    .await
}

/// The activities that happened on a named set of Messages.
pub(crate) async fn for_messages(
    pool: &DbPool,
    task_id: &str,
    message_uuids: &[String],
) -> Result<Vec<Activity>, sqlx::Error> {
    if message_uuids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, StoredActivity>(read_activities!(
        "task_id = $1 AND message_uuid::text = ANY($2) ORDER BY position, ordinal, activity_id"
    ))
    .bind(task_id)
    .bind(message_uuids)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(|row| row.0).collect())
}

/// The activities named directly by their own id — the ones that happened on no
/// Message and so are named by the change rather than by a Message uuid.
pub(crate) async fn for_activity_ids(
    pool: &DbPool,
    task_id: &str,
    activity_ids: &[String],
) -> Result<Vec<Activity>, sqlx::Error> {
    if activity_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, StoredActivity>(read_activities!(
        "task_id = $1 AND activity_id::text = ANY($2) ORDER BY position, ordinal, activity_id"
    ))
    .bind(task_id)
    .bind(activity_ids)
    .fetch_all(pool)
    .await
    .map(|rows| rows.into_iter().map(|row| row.0).collect())
}

/// One tool call by the id it was made under. One row, found by an index: the
/// call and its outcome are one row, so there is no second lookup for whichever
/// later Message carried the result.
pub(crate) async fn find_tool_call(
    pool: &DbPool,
    task_id: &str,
    tool_use_id: &str,
) -> Result<Option<Activity>, sqlx::Error> {
    sqlx::query_as::<_, StoredActivity>(read_activities!("task_id = $1 AND tool_use_id = $2"))
        .bind(task_id)
        .bind(tool_use_id)
        .fetch_optional(pool)
        .await
        .map(|row| row.map(|row| row.0))
}

/// The newest `limit` activities of the subagent the call `parent` spawned,
/// newest first.
pub(crate) async fn newest_under_call(
    connection: &mut sqlx::PgConnection,
    task_id: &str,
    parent: &str,
    limit: i64,
) -> Result<Vec<Activity>, sqlx::Error> {
    sqlx::query_as::<_, StoredActivity>(read_activities!(
        "task_id = $1 AND parent_tool_use_id = $2 \
         ORDER BY position DESC, ordinal DESC, activity_id DESC LIMIT $3"
    ))
    .bind(task_id)
    .bind(parent)
    .bind(limit)
    .fetch_all(connection)
    .await
    .map(|rows| rows.into_iter().map(|row| row.0).collect())
}

/// The Task's newest `prompt_suggested` activity.
pub(crate) async fn latest_prompt_suggestion(
    pool: &DbPool,
    task_id: &str,
) -> Result<Option<Activity>, sqlx::Error> {
    sqlx::query_as::<_, StoredActivity>(read_activities!(
        "task_id = $1 AND kind = 'prompt_suggested' \
         ORDER BY position DESC, ordinal DESC, activity_id DESC LIMIT 1"
    ))
    .bind(task_id)
    .fetch_optional(pool)
    .await
    .map(|row| row.map(|row| row.0))
}

struct StoredActivity(Activity);

struct VersionedActivity(Activity, String);

impl sqlx::FromRow<'_, PgRow> for VersionedActivity {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let stored = <StoredActivity as sqlx::FromRow<'_, PgRow>>::from_row(row)?;
        Ok(Self(stored.0, row.try_get("version")?))
    }
}

impl sqlx::FromRow<'_, PgRow> for StoredActivity {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        let kind: String = row.try_get("kind")?;
        let status: String = row.try_get("status")?;
        Ok(Self(Activity {
            activity_id: row.try_get("activity_id")?,
            task_id: row.try_get("task_id")?,
            position: row.try_get("position")?,
            ordinal: row.try_get("ordinal")?,
            message_uuid: row.try_get("message_uuid")?,
            parent_uuid: row.try_get("parent_uuid")?,
            kind: kind
                .parse()
                .map_err(|e: String| sqlx::Error::ColumnDecode {
                    index: "kind".to_string(),
                    source: e.into(),
                })?,
            status: match status.as_str() {
                "in_progress" => ActivityStatus::InProgress,
                "completed" => ActivityStatus::Completed,
                "failed" => ActivityStatus::Failed,
                other => {
                    return Err(sqlx::Error::ColumnDecode {
                        index: "status".to_string(),
                        source: format!("unknown activity status: {other:?}").into(),
                    });
                }
            },
            tool_use_id: row.try_get("tool_use_id")?,
            summary: row.try_get("summary")?,
            payload: row.try_get("payload")?,
            detail: row.try_get("detail")?,
            is_error: row.try_get("is_error")?,
            created_at: row.try_get("created_at")?,
        }))
    }
}

/// Of the tool calls `tool_use_ids` names, the ones no longer in progress.
pub(crate) async fn settled_calls(
    pool: &DbPool,
    task_id: &str,
    tool_use_ids: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    if tool_use_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        r#"SELECT tool_use_id
           FROM conversation_activities
           WHERE task_id = $1
             AND tool_use_id = ANY($2)
             AND kind = 'tool_call'
             AND status <> 'in_progress'"#,
    )
    .bind(task_id)
    .bind(tool_use_ids)
    .fetch_all(pool)
    .await
}

/// Whether the call `tool_use_id` has an outcome that still stands: the agent's
/// own result, or a message that answered it. Cancelling or rewinding the
/// message leaves the call settled, so its status alone does not say.
pub(crate) async fn has_standing_outcome(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: &str,
    tool_use_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1 FROM conversation_activities a
                WHERE a.task_id = $1 AND a.tool_use_id = $2 AND a.status <> $3
                  AND (a.frozen
                       OR EXISTS (
                           SELECT 1 FROM trajectory_events e
                            WHERE e.id = a.result_event_id
                              AND NOT EXISTS (
                                  SELECT 1 FROM task_rewound_turns r
                                   WHERE r.task_id = a.task_id
                                     AND r.turn_number = e.turn_number))
                       OR EXISTS (
                           SELECT 1 FROM conversation_activities answer
                             JOIN task_inbox i ON i.id = answer.inbox_id
                            WHERE answer.task_id = a.task_id AND answer.kind = $4
                              AND answer.payload ->> 'requestId' = a.tool_use_id
                              AND i.status = ANY($5))))"#,
    )
    .bind(task_id)
    .bind(tool_use_id)
    .bind(ActivityStatus::InProgress.as_str())
    .bind(ActivityKind::UserInputResolved.as_str())
    .bind(&InboxStatus::STANDING_WIRE[..])
    .fetch_one(&mut **tx)
    .await
}

#[cfg(test)]
mod tests {
    use moatless_types::activity::ActivityKind;

    /// The SQL narrowing and the enum are two spellings of one list. A kind the
    /// enum knows but the SQL leaves out is a row this build writes and then
    /// never reads back.
    #[test]
    fn every_known_kind_is_readable() {
        let narrowing = known_kinds!();
        for kind in ActivityKind::ALL {
            assert!(
                narrowing.contains(&format!("'{}'", kind.as_str())),
                "{} is written but the read narrows it away",
                kind.as_str()
            );
        }
        // And nothing else: a name in the SQL that no kind spells is one the
        // decode would refuse anyway.
        assert_eq!(
            narrowing.matches('\'').count() / 2,
            ActivityKind::ALL.len(),
            "the SQL names exactly the kinds the enum does"
        );
    }
}
