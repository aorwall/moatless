//! `task_inbox` reads and writes.

use sqlx::{AssertSqlSafe, Postgres, Transaction};
use uuid::Uuid;

use moatless_core::db::DbPool;
use moatless_types::event::EventType;
use moatless_types::sandbox::SandboxDesiredState;
use moatless_types::task::{TaskStatus, TaskTurnSubType, TurnStatus};

use super::models::{DeliveryOptions, InboxItem, InboxRow, InboxStatus, NewInboxItem, RunStamp};

/// Locks the Task's row until `tx` ends. Take it before the INSERT's FK lock
/// rather than upgrading that one, or two senders deadlock; Sandbox and feed
/// locks follow it.
pub(crate) async fn lock_task(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT task_id FROM tasks WHERE task_id = $1 FOR UPDATE")
        .bind(task_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Inserts `item`, or returns `None` when its id or its Adapter message id is
/// already stored: a redelivery, which must not wake the Sandbox again.
pub(crate) async fn submit(
    tx: &mut Transaction<'_, Postgres>,
    item: &NewInboxItem,
) -> Result<Option<InboxItem>, sqlx::Error> {
    let consumes_context = item.answers_tool_use_id.is_none()
        && !matches!(item.origin, super::models::InboxOrigin::Sandbox);
    if consumes_context {
        lock_task(tx, &item.task_id).await?;
    }
    let origin = &item.origin;
    let channel = origin.channel();
    let sender = origin.sender();
    let options = serde_json::to_value(&item.options).map_err(|e| sqlx::Error::Encode(e.into()))?;
    let row: Option<InboxRow> = sqlx::query_as(
        r#"INSERT INTO task_inbox
               (id, task_id, text, file_ids, delivery_options, answers_tool_use_id, origin,
                sent_by, source_task_id, external_sender_id, external_author,
                adapter, external_message_id, external_subject_key, external_source_name)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
           ON CONFLICT DO NOTHING
           RETURNING *"#,
    )
    .bind(item.id)
    .bind(&item.task_id)
    .bind(&item.text)
    .bind(&item.file_ids)
    .bind(options)
    .bind(&item.answers_tool_use_id)
    .bind(origin.as_str())
    .bind(origin.sent_by())
    .bind(origin.source_task_id())
    .bind(sender.and_then(|s| s.id.as_deref()))
    .bind(sender.and_then(|s| s.author.as_deref()))
    .bind(channel.map(|c| c.adapter.as_str()))
    .bind(channel.map(|c| c.external_message_id.as_str()))
    .bind(channel.and_then(|c| c.subject_key.as_deref()))
    .bind(channel.and_then(|c| c.source_name.as_deref()))
    .fetch_optional(&mut **tx)
    .await?;
    let Some(mut row) = row else {
        return Ok(None);
    };

    if consumes_context {
        let mut contexts = crate::task::merge_back_dao::take(tx, &item.task_id).await?;
        contexts.extend(
            crate::task::side_chat_dao::first_message_context(tx, &item.task_id, item.id).await?,
        );
        if !contexts.is_empty() {
            let mut options = item.options.clone();
            options.contexts.extend(contexts);
            row.delivery_options =
                Some(serde_json::to_value(options).map_err(|e| sqlx::Error::Encode(e.into()))?);
            sqlx::query("UPDATE task_inbox SET delivery_options = $2 WHERE id = $1")
                .bind(item.id)
                .bind(&row.delivery_options)
                .execute(&mut **tx)
                .await?;
        }
    }

    // The reconciler must see waiting work while the pod is down, so the wake
    // signal lives on the `sandboxes` row and commits with the item. Ahead of
    // the Projector's change-feed writes, per the lock order in
    // `moatless_core::change_feed`.
    sqlx::query(
        r#"UPDATE sandboxes s
              SET pending_work_at = GREATEST(s.pending_work_at, NOW()),
                  updated_at = NOW()
             FROM tasks t
            WHERE t.task_id = $1
              AND s.sandbox_id = t.sandbox_id"#,
    )
    .bind(&item.task_id)
    .execute(&mut **tx)
    .await?;

    InboxItem::try_from(row).map(Some)
}

/// An item that waits out a running turn: sent to the queue, or to start a
/// fresh session, which cannot steer into the running one. What [`pending`]
/// holds back is what the queue commands may change, so both read this.
macro_rules! waits {
    () => {
        "COALESCE(delivery_options ? 'queue' \
                  OR (delivery_options ->> 'startFresh')::boolean, false)"
    };
}

/// An item `i` a person's Stop holds: one that `waits!`, is not `after_stop`
/// and was sent before the Task's newest turn was stopped. Only a wake nobody
/// asked for reads this; the next send takes the held items too.
///
/// The turn's first `stopped` event names who stopped it: a later idle stop of
/// the Sandbox logs its own. A platform stop holds nothing.
fn held_by_stop() -> String {
    format!(
        r#"{waits} AND NOT COALESCE((i.delivery_options ->> 'afterStop')::boolean, false)
            AND EXISTS (
              SELECT 1 FROM task_turns last
               WHERE last.task_id = i.task_id AND last.status = '{stopped_turn}'
                 AND (last.ended_at IS NULL OR i.created_at <= last.ended_at)
                 AND NOT EXISTS (
                     SELECT 1 FROM task_turns later
                      WHERE later.task_id = last.task_id
                        AND later.turn_number > last.turn_number)
                 AND COALESCE((
                     SELECT e.payload ->> 'source' FROM task_events e
                      WHERE e.task_id = last.task_id AND e.turn_number = last.turn_number
                        AND e.type = '{agent}' AND e.sub_type = '{stopped}'
                      ORDER BY e.id LIMIT 1), 'user') = 'user')"#,
        waits = waits!(),
        stopped_turn = TurnStatus::Stopped.as_str(),
        agent = EventType::Agent.as_str(),
        stopped = TaskTurnSubType::Stopped.as_str(),
    )
}

/// Oldest first, at most `limit`, less every item that `waits!` when
/// `hold_queued`. A reordered item takes its `queue_order` place ahead of
/// later arrivals.
pub(crate) async fn pending(
    pool: &DbPool,
    task_id: &str,
    limit: u32,
    hold_queued: bool,
) -> Result<Vec<InboxItem>, sqlx::Error> {
    let rows: Vec<InboxRow> = sqlx::query_as(concat!(
        r#"SELECT * FROM task_inbox
            WHERE task_id = $1 AND status = 'pending'
              AND NOT ($3 AND "#,
        waits!(),
        r#")
            ORDER BY queue_order NULLS LAST, created_at, id
            LIMIT $2"#,
    ))
    .bind(task_id)
    .bind(i64::from(limit))
    .bind(hold_queued)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(InboxItem::try_from).collect()
}

/// The items `turn_number` delivered, oldest first.
pub(crate) async fn delivered_in_turn(
    pool: &DbPool,
    task_id: &str,
    turn_number: i32,
) -> Result<Vec<InboxItem>, sqlx::Error> {
    let rows: Vec<InboxRow> = sqlx::query_as(
        r#"SELECT * FROM task_inbox
            WHERE task_id = $1 AND turn_number = $2 AND status = 'delivered'
            ORDER BY created_at, id"#,
    )
    .bind(task_id)
    .bind(turn_number)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(InboxItem::try_from).collect()
}

/// The `tool_response` of the answer `tool_use_id` already has, waiting or
/// delivered. A cancelled or rewound one reached no conversation that still
/// stands.
pub(crate) async fn answer_to(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    tool_use_id: &str,
) -> Result<Option<serde_json::Value>, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT COALESCE(delivery_options -> 'toolResponse', 'null'::jsonb)
             FROM task_inbox
            WHERE task_id = $1 AND answers_tool_use_id = $2 AND status = ANY($3)
            ORDER BY created_at
            LIMIT 1"#,
    )
    .bind(task_id)
    .bind(tool_use_id)
    .bind(&InboxStatus::STANDING_WIRE[..])
    .fetch_optional(&mut **tx)
    .await
}

pub(crate) async fn find(pool: &DbPool, id: Uuid) -> Result<Option<InboxItem>, sqlx::Error> {
    let row: Option<InboxRow> = sqlx::query_as("SELECT * FROM task_inbox WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.map(InboxItem::try_from).transpose()
}

/// Turn a pending `queue` item into one that steers. `false` when the item is
/// not a pending `queue` item in `task_id`: delivered already, sent to steer,
/// never sent there, or one that asks for a result, which must open its turn.
pub(crate) async fn steer(pool: &DbPool, task_id: &str, id: Uuid) -> Result<bool, sqlx::Error> {
    let steered: Option<Uuid> = sqlx::query_scalar(
        r#"UPDATE task_inbox
              SET delivery_options = delivery_options - 'queue'
            WHERE task_id = $1 AND id = $2 AND status = 'pending'
              AND delivery_options ? 'queue'
              AND NOT delivery_options ? 'outputSchema'
        RETURNING id"#,
    )
    .bind(task_id)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(steered.is_some())
}

/// Drop `after_stop` from `task_id`'s pending items, so [`held_by_stop`] covers
/// them again.
pub(crate) async fn clear_after_stop(pool: &DbPool, task_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"UPDATE task_inbox
              SET delivery_options = delivery_options - 'afterStop'
            WHERE task_id = $1 AND status = $2
              AND delivery_options ? 'afterStop'"#,
    )
    .bind(task_id)
    .bind(InboxStatus::Pending.as_str())
    .execute(pool)
    .await
    .map(|_| ())
}

/// Withdraw one pending `queue` item before any turn takes it. `false` when it
/// is not a pending `queue` item in `task_id`.
pub(crate) async fn cancel_queued(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    id: Uuid,
) -> Result<bool, sqlx::Error> {
    let cancelled: Option<Uuid> = sqlx::query_scalar(concat!(
        r#"UPDATE task_inbox
              SET status = 'cancelled'
            WHERE task_id = $1 AND id = $2 AND status = 'pending'
              AND "#,
        waits!(),
        r#"
        RETURNING id"#,
    ))
    .bind(task_id)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    if cancelled.is_some() {
        clear_settled_pending_work(tx, task_id).await?;
    }
    Ok(cancelled.is_some())
}

/// Replace a pending `queue` item's text, and its files when `file_ids` is
/// `Some`. `false` when it is not a pending `queue` item in `task_id`.
pub(crate) async fn edit_queued(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    id: Uuid,
    text: &str,
    file_ids: Option<&[String]>,
) -> Result<bool, sqlx::Error> {
    let edited: Option<Uuid> = sqlx::query_scalar(concat!(
        r#"UPDATE task_inbox
              SET text = $3, file_ids = COALESCE($4, file_ids)
            WHERE task_id = $1 AND id = $2 AND status = 'pending'
              AND "#,
        waits!(),
        r#"
        RETURNING id"#,
    ))
    .bind(task_id)
    .bind(id)
    .bind(text)
    .bind(file_ids)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(edited.is_some())
}

/// Where [`reorder_queued`] puts an item among the pending `queue` items.
#[derive(Debug, Clone, Copy)]
pub(crate) enum QueueSlot {
    /// Ahead of every other, which is the first a fetch between turns takes.
    First,
    /// Just before this item, or at the end when it is not waiting.
    Before(Uuid),
    Last,
}

/// Move one pending `queue` item to `slot`, renumbering every pending `queue`
/// item of `task_id`. Returns the renumbered ids, empty when `id` is not one of
/// them.
pub(crate) async fn reorder_queued(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    id: Uuid,
    slot: QueueSlot,
) -> Result<Vec<Uuid>, sqlx::Error> {
    // Locked, so two reorders of one queue cannot interleave their renumbering.
    let mut order: Vec<Uuid> = sqlx::query_scalar(concat!(
        r#"SELECT id FROM task_inbox
            WHERE task_id = $1 AND status = 'pending' AND "#,
        waits!(),
        r#"
            ORDER BY queue_order NULLS LAST, created_at, id
            FOR UPDATE"#,
    ))
    .bind(task_id)
    .fetch_all(&mut **tx)
    .await?;
    let Some(from) = order.iter().position(|queued| *queued == id) else {
        return Ok(Vec::new());
    };
    order.remove(from);
    let to = match slot {
        QueueSlot::First => 0,
        QueueSlot::Before(before) => order
            .iter()
            .position(|queued| *queued == before)
            .unwrap_or(order.len()),
        QueueSlot::Last => order.len(),
    };
    order.insert(to, id);
    sqlx::query(
        r#"UPDATE task_inbox i
              SET queue_order = o.ordinality::int
             FROM unnest($1::uuid[]) WITH ORDINALITY AS o(id, ordinality)
            WHERE i.id = o.id"#,
    )
    .bind(&order)
    .execute(&mut **tx)
    .await?;
    Ok(order)
}

/// The newest pending item on `task_id` that `sender_id` sent through
/// `adapter` about `subject_key`, locked until `tx` ends.
pub(crate) async fn lock_pending_from_subject(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    adapter: &str,
    subject_key: &str,
    sender_id: &str,
) -> Result<Option<InboxItem>, sqlx::Error> {
    let row: Option<InboxRow> = sqlx::query_as(
        r#"SELECT * FROM task_inbox
            WHERE task_id = $1 AND status = 'pending'
              AND adapter = $2 AND external_subject_key = $3
              AND external_sender_id = $4
            ORDER BY created_at DESC, id DESC
            LIMIT 1
            FOR UPDATE"#,
    )
    .bind(task_id)
    .bind(adapter)
    .bind(subject_key)
    .bind(sender_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.map(InboxItem::try_from).transpose()
}

/// Replace a pending item's text and delivery options. `false` when it is no
/// longer pending.
pub(crate) async fn rewrite_pending(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    text: &str,
    options: &DeliveryOptions,
) -> Result<bool, sqlx::Error> {
    let options = serde_json::to_value(options).map_err(|e| sqlx::Error::Encode(e.into()))?;
    let rewritten: Option<Uuid> = sqlx::query_scalar(
        r#"UPDATE task_inbox
              SET text = $2, delivery_options = $3
            WHERE id = $1 AND status = 'pending'
        RETURNING id"#,
    )
    .bind(id)
    .bind(text)
    .bind(options)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(rewritten.is_some())
}

/// Cancel every pending item addressed to one of `task_ids`, and returns how
/// many it cancelled. An item a task sent to an inbox outside `task_ids` stays:
/// the caller is authorized for these tasks' inboxes only.
pub(crate) async fn dispose_pending(
    tx: &mut Transaction<'_, Postgres>,
    task_ids: &[String],
) -> Result<u64, sqlx::Error> {
    let inboxes: Vec<String> = sqlx::query_scalar(
        r#"UPDATE task_inbox
              SET status = 'cancelled'
            WHERE status = 'pending'
              AND task_id = ANY($1)
        RETURNING task_id"#,
    )
    .bind(task_ids)
    .fetch_all(&mut **tx)
    .await?;
    let mut settled = inboxes.clone();
    settled.sort();
    settled.dedup();
    for task_id in &settled {
        clear_settled_pending_work(tx, task_id).await?;
    }
    Ok(inboxes.len() as u64)
}

/// Marks the pending items among `ids`; delivered ones are left as they are.
/// Decides the turn's trigger when this is its first delivery.
pub(crate) async fn mark_delivered(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    ids: &[Uuid],
    run: &RunStamp,
) -> Result<u64, sqlx::Error> {
    let marked: Vec<Uuid> = sqlx::query_scalar(
        r#"UPDATE task_inbox
              SET status = 'delivered', delivered_at = NOW(),
                  run_id = $3, session_id = $4, turn_number = $5
            WHERE task_id = $1 AND id = ANY($2) AND status = 'pending'
        RETURNING id"#,
    )
    .bind(task_id)
    .bind(ids)
    .bind(&run.run_id)
    .bind(&run.session_id)
    .bind(run.turn_number)
    .fetch_all(&mut **tx)
    .await?;
    // Only what this call moved: a redelivered id must not decide a turn.
    decide_trigger(tx, task_id, &marked, run.turn_number).await?;
    ask_output(tx, task_id, &marked, run.turn_number).await?;
    clear_settled_pending_work(tx, task_id).await?;
    Ok(marked.len() as u64)
}

/// Record on `turn_number` the Task whose item opened it: the earliest
/// non-`sandbox` item of its first delivery, `NULL` for a person or the
/// platform. Later deliveries leave it, so neither side takes over the other's
/// turn. A turn only `sandbox` items opened takes the previous turn's trigger,
/// since the turn that armed the wake owes the answer.
async fn decide_trigger(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    ids: &[Uuid],
    turn_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"WITH delivered AS (
               SELECT source_task_id, origin, created_at, id
                 FROM task_inbox
                WHERE task_id = $1 AND id = ANY($2)
           ),
           opener AS (
               SELECT source_task_id FROM delivered
                WHERE origin <> 'sandbox'
                ORDER BY created_at, id LIMIT 1
           )
           UPDATE task_turns
              SET trigger_decided = true,
                  triggered_by_task_id = CASE
                      WHEN EXISTS (SELECT 1 FROM opener) THEN (SELECT source_task_id FROM opener)
                      ELSE (SELECT prev.triggered_by_task_id FROM task_turns prev
                             WHERE prev.task_id = $1 AND prev.turn_number < $3
                             ORDER BY prev.turn_number DESC LIMIT 1)
                  END
            WHERE task_id = $1 AND turn_number = $3 AND NOT trigger_decided
              AND EXISTS (SELECT 1 FROM delivered)"#,
    )
    .bind(task_id)
    .bind(ids)
    .bind(turn_number)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Record on `turn_number` the output schema one of `ids` asks it for.
async fn ask_output(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
    ids: &[Uuid],
    turn_number: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"UPDATE task_turns t
              SET output_schema = i.delivery_options -> 'outputSchema'
             FROM task_inbox i
            WHERE t.task_id = $1 AND t.turn_number = $3
              AND i.task_id = $1 AND i.id = ANY($2)
              AND i.delivery_options ? 'outputSchema'"#,
        task_id,
        ids,
        turn_number,
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Drop the Sandbox's wake signal once nothing is waiting on it.
///
/// Runs after the rows it settles change, in their transaction; the condition
/// is exact, or it either drops a peer's pending work or wakes the Sandbox
/// forever.
pub(crate) async fn clear_settled_pending_work(
    tx: &mut Transaction<'_, Postgres>,
    task_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"UPDATE sandboxes s
              SET pending_work_at = NULL, updated_at = NOW()
             FROM tasks t
            WHERE t.task_id = $1
              AND s.sandbox_id = t.sandbox_id
              AND s.pending_work_at IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1
                    FROM task_inbox i
                    JOIN tasks peer ON peer.task_id = i.task_id
                   WHERE peer.sandbox_id = s.sandbox_id
                     AND i.status = 'pending'
              )"#,
    )
    .bind(task_id)
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

/// Every open Task waiting since before `cutoff`, longest first, with since
/// when: on a pending item no open turn will take, or on a newest turn that an
/// idle or system stop cut off. Leaves out a removed Sandbox, one stopped by a
/// person, a crash or cleanup, and an item [`held_by_stop`] covers.
pub(crate) async fn stranded(
    pool: &DbPool,
    cutoff: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(String, chrono::DateTime<chrono::Utc>)>, sqlx::Error> {
    let sql = format!(
        r#"SELECT t.task_id, MIN(i.created_at) AS waiting_since
             FROM task_inbox i
             JOIN tasks t ON t.task_id = i.task_id
             JOIN sandboxes s ON s.sandbox_id = t.sandbox_id
            WHERE i.status = 'pending'
              AND t.status = $2
              AND (s.desired_state = $5
                   OR (s.desired_state = $6
                       AND COALESCE(s.stop_reason, 'system') IN ('idle_reaper', 'system')))
              AND NOT EXISTS (
                  SELECT 1 FROM task_turns tt
                   WHERE tt.task_id = t.task_id AND tt.status = ANY($3)
              )
              AND NOT ({held})
            GROUP BY t.task_id
           HAVING MIN(i.created_at) < $1
           UNION ALL
           SELECT t.task_id, tt.interrupted_at
             FROM sandboxes s
             JOIN tasks t ON t.sandbox_id = s.sandbox_id
             JOIN task_turns tt ON tt.task_id = t.task_id
            WHERE s.desired_state = $6
              AND COALESCE(s.stop_reason, 'system') IN ('idle_reaper', 'system')
              AND t.status = $2
              AND tt.status = $4
              AND tt.interrupted_at < $1
              -- Cut off by this stop: a turn an earlier pod left behind had its
              -- recovery, and waking for it again would repeat every idle stop.
              AND tt.interrupted_at >= s.desired_state_updated_at
              -- Bounds the wakes a rollout sets off for turns lost long ago.
              AND tt.interrupted_at > $1 - INTERVAL '1 day'
              AND NOT EXISTS (
                  SELECT 1 FROM task_turns later
                   WHERE later.task_id = tt.task_id AND later.turn_number > tt.turn_number
              )
            ORDER BY waiting_since"#,
        held = held_by_stop(),
    );
    sqlx::query_as(AssertSqlSafe(sql))
        .bind(cutoff)
        .bind(TaskStatus::Open.as_str())
        .bind(&TurnStatus::OPEN_WIRE[..])
        .bind(TurnStatus::Interrupted.as_str())
        .bind(SandboxDesiredState::Running.as_str())
        .bind(SandboxDesiredState::Stopped.as_str())
        .fetch_all(pool)
        .await
}

/// Every open Task sharing `task_id`'s Sandbox with a pending item to wake for.
/// Empty while `pending_work_at` stands means [`held_by_stop`] covers every item,
/// which `clear_settled_pending_work` still counts.
pub(crate) async fn members_awaiting_dispatch(
    pool: &DbPool,
    task_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let sql = format!(
        r#"SELECT peer.task_id
             FROM tasks t
             JOIN tasks peer ON peer.sandbox_id = t.sandbox_id
            WHERE t.task_id = $1
              AND peer.status = ANY($2)
              AND EXISTS (
                  SELECT 1 FROM task_inbox i
                   WHERE i.task_id = peer.task_id AND i.status = 'pending'
                     AND NOT ({held})
              )
            ORDER BY peer.created_at_db NULLS LAST, peer.task_id"#,
        held = held_by_stop(),
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(task_id)
        .bind(&TaskStatus::LIVE_WIRE[..])
        .fetch_all(pool)
        .await
}

/// Marks a seeded item delivered as history: stamped, with no trigger decided.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn seed_delivered(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    delivered_at: chrono::DateTime<chrono::Utc>,
    session_id: Option<&str>,
    turn_number: Option<i32>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"UPDATE task_inbox
              SET status = 'delivered', delivered_at = $2, session_id = $3, turn_number = $4
            WHERE id = $1"#,
    )
    .bind(id)
    .bind(delivered_at)
    .bind(session_id)
    .bind(turn_number)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
