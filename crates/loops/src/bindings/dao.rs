//! The `task_bindings` store.
//!
//! Private to this crate. [`crate::bindings::operations::Bindings`] is the one
//! surface on these queries, and the narrow read seams in `bindings::ports`
//! answer a peer that only asks about Bindings.

use chrono::{DateTime, Utc};
use sqlx::AssertSqlSafe;

use moatless_core::db::DbPool;

use super::persistence::TaskBindingRow;
use moatless_adapter_model::binding::ADAPTER_EVENT_BINDING_ORIGIN;
use moatless_types::adapter::TaskBinding;
use moatless_types::pull_request_key::{
    PULL_REQUEST_SUBJECT_KIND, alternate_pull_request_subject, is_pull_request_subject_kind,
};

/// Flat row returned by [`PgTaskBindingDao::find_recent_for_loop`]. Binding
/// columns are optional — schedule loops spawn tasks without a binding.
#[derive(sqlx::FromRow, Debug)]
pub(crate) struct LoopRecentTaskRow {
    pub task_id: String,
    pub short_id: Option<String>,
    pub title: Option<String>,
    pub status: String,
    pub task_created_at: String,
    // binding fields (None for schedule loops — no return-channel binding)
    pub binding_id: Option<String>,
    pub adapter_kind: Option<String>,
    pub subject_kind: Option<String>,
    pub subject_key: Option<String>,
    pub connection_id: Option<String>,
    pub loop_id: Option<String>,
    pub destination_config: Option<serde_json::Value>,
    pub metadata: Option<serde_json::Value>,
    pub last_external_event_id: Option<String>,
    pub origin: Option<String>,
    pub binding_created_at: Option<DateTime<Utc>>,
    pub last_event_at: Option<DateTime<Utc>>,
}

/// Flat row returned by the batch binding query.
#[derive(sqlx::FromRow, Debug)]
pub(crate) struct TaskBindingInfo {
    pub task_id: String,
    pub loop_id: String,
    pub adapter_kind: String,
    pub source_id: String,
    pub source_name: Option<String>,
}

pub(crate) struct PgTaskBindingDao(DbPool);

impl PgTaskBindingDao {
    /// Construct over a pool. The only way to build one — ad-hoc construction
    /// at use sites is what the composition-root invariant bans, so the field
    /// is private and [`crate::compose::loop_graph`] is the only caller.
    pub(crate) fn new(pool: DbPool) -> Self {
        Self(pool)
    }

    /// Batch-fetch the task-list display projection — one row per binding, with
    /// the owning loop's `source_matcher`/`source_name` joined in from
    /// `subscriptions` for labelling.
    pub(crate) async fn get_bindings_for_tasks(
        &self,
        task_ids: &[String],
    ) -> Result<Vec<TaskBindingInfo>, sqlx::Error> {
        if task_ids.is_empty() {
            return Ok(vec![]);
        }
        sqlx::query_as::<_, TaskBindingInfo>(
            r#"SELECT tb.task_id,
                  COALESCE(aes.loop_id, '') AS loop_id,
                  tb.adapter_kind AS adapter_kind,
                  COALESCE(aes.source_matcher, tb.subject_key) AS source_id,
                  aes.source_name
           FROM task_bindings tb
           -- subscriptions is owned by loops::dao; this is a
           -- read-only enrichment join (source_matcher/source_name for display).
           LEFT JOIN subscriptions aes ON aes.loop_id = tb.loop_id
           WHERE tb.task_id = ANY($1)"#,
        )
        .bind(task_ids)
        .fetch_all(&self.0)
        .await
    }
}

/// A subject and the other form its rows may be stored under, the subject
/// itself twice when it has none. A query matches either with [`SUBJECT_MATCH`].
pub(crate) fn subject_forms(subject_kind: &str, subject_key: &str) -> [String; 4] {
    let (other_kind, other_key) = alternate_pull_request_subject(subject_kind, subject_key)
        .map_or_else(
            || (subject_kind.to_string(), subject_key.to_string()),
            |(kind, key)| (kind.to_string(), key),
        );
    [
        subject_kind.to_string(),
        subject_key.to_string(),
        other_kind,
        other_key,
    ]
}

/// Matches a row stored under either of [`subject_forms`], bound in order
/// from `$first`.
pub(crate) fn subject_match(first: usize) -> String {
    format!(
        "((subject_kind = ${first} AND subject_key = ${}) \
          OR (subject_kind = ${} AND subject_key = ${}))",
        first + 1,
        first + 2,
        first + 3
    )
}

const TASK_BINDING_SELECT: &str = r#"
    SELECT id,
           task_id,
           adapter_kind AS adapter_kind,
           subject_kind,
           subject_key,
           connection_id,
           loop_id AS loop_id,
           destination_config AS destination_config,
           metadata,
           last_external_event_id AS last_external_event_id,
           origin AS origin,
           created_at,
           last_event_at,
           external_review_decision,
           external_mergeable_state,
           active,
           deactivated_at,
           watching
    FROM task_bindings
"#;

/// The queries, reached only through [`crate::bindings::operations::Bindings`].
impl PgTaskBindingDao {
    pub(crate) async fn find_by_id(&self, id: &str) -> Result<Option<TaskBinding>, sqlx::Error> {
        let row = sqlx::query_as::<_, TaskBindingRow>(AssertSqlSafe(format!(
            "{TASK_BINDING_SELECT} WHERE id = $1"
        )))
        .bind(id)
        .fetch_optional(&self.0)
        .await?;
        Ok(row.map(TaskBinding::from))
    }

    pub(crate) async fn find_by_subject(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<Vec<TaskBinding>, sqlx::Error> {
        let forms = subject_forms(subject_kind, subject_key);
        let rows = sqlx::query_as::<_, TaskBindingRow>(AssertSqlSafe(format!(
            "{TASK_BINDING_SELECT} WHERE adapter_kind = $1 AND {} ORDER BY created_at ASC",
            subject_match(2)
        )))
        .bind(adapter_kind)
        .bind(&forms[0])
        .bind(&forms[1])
        .bind(&forms[2])
        .bind(&forms[3])
        .fetch_all(&self.0)
        .await?;
        Ok(rows.into_iter().map(TaskBinding::from).collect())
    }

    pub(crate) async fn find_watched(
        &self,
        subject_kinds: &[&str],
    ) -> Result<Vec<TaskBinding>, sqlx::Error> {
        let kinds: Vec<String> = subject_kinds.iter().map(|k| (*k).to_string()).collect();
        let rows = sqlx::query_as::<_, TaskBindingRow>(AssertSqlSafe(format!(
            "{TASK_BINDING_SELECT} WHERE active AND watching AND subject_kind = ANY($1) ORDER BY created_at ASC"
        )))
        .bind(&kinds)
        .fetch_all(&self.0)
        .await?;
        Ok(rows.into_iter().map(TaskBinding::from).collect())
    }

    pub(crate) async fn find_by_task_id(
        &self,
        task_id: &str,
    ) -> Result<Vec<TaskBinding>, sqlx::Error> {
        let rows = sqlx::query_as::<_, TaskBindingRow>(AssertSqlSafe(format!(
            "{TASK_BINDING_SELECT} WHERE task_id = $1 ORDER BY created_at ASC"
        )))
        .bind(task_id)
        .fetch_all(&self.0)
        .await?;
        Ok(rows.into_iter().map(TaskBinding::from).collect())
    }

    pub(crate) async fn find_by_task_id_and_subject(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<Option<TaskBinding>, sqlx::Error> {
        let forms = subject_forms(subject_kind, subject_key);
        let row = sqlx::query_as::<_, TaskBindingRow>(AssertSqlSafe(format!(
            "{TASK_BINDING_SELECT} WHERE task_id = $1 AND adapter_kind = $2 AND {} \
             ORDER BY created_at ASC LIMIT 1",
            subject_match(3)
        )))
        .bind(task_id)
        .bind(adapter_kind)
        .bind(&forms[0])
        .bind(&forms[1])
        .bind(&forms[2])
        .bind(&forms[3])
        .fetch_optional(&self.0)
        .await?;
        Ok(row.map(TaskBinding::from))
    }

    pub(crate) async fn find_provider_event_created_for_subject(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<Option<TaskBinding>, sqlx::Error> {
        let forms = subject_forms(subject_kind, subject_key);
        let row = sqlx::query_as::<_, TaskBindingRow>(AssertSqlSafe(format!(
            "{TASK_BINDING_SELECT} WHERE adapter_kind = $1 AND {} AND origin = $6 \
             ORDER BY created_at ASC LIMIT 1",
            subject_match(2)
        )))
        .bind(adapter_kind)
        .bind(&forms[0])
        .bind(&forms[1])
        .bind(&forms[2])
        .bind(&forms[3])
        .bind(ADAPTER_EVENT_BINDING_ORIGIN)
        .fetch_optional(&self.0)
        .await?;
        Ok(row.map(TaskBinding::from))
    }

    /// Whitelist of allowed `destination_config` keys for
    /// [`Self::find_by_destination_field`], whose field name is
    /// interpolated into the SQL — an untrusted value here would be a SQL
    /// injection vector.
    const ALLOWED_DESTINATION_FIELDS: &'static [&'static str] = &["issue_id"];

    /// Look up bindings, active or not, whose `destination_config->>field_name`
    /// equals `field_value`. Routes an inbound event that carries a destination-scoped
    /// identifier (e.g. Linear `issue_id`) rather than the binding's
    /// `subject_key`.
    pub(crate) async fn find_by_destination_field(
        &self,
        adapter_kind: &str,
        subject_kind: &str,
        field_name: &str,
        field_value: &str,
    ) -> Result<Vec<TaskBinding>, sqlx::Error> {
        if !Self::ALLOWED_DESTINATION_FIELDS.contains(&field_name) {
            return Err(sqlx::Error::Protocol(format!(
                "find_by_destination_field: field_name '{field_name}' not allowed"
            )));
        }
        let sql = format!(
            "{TASK_BINDING_SELECT} WHERE adapter_kind = $1 \
               AND subject_kind = $2 \
               AND destination_config->>'{field_name}' = $3 \
               AND COALESCE(destination_config->>'pending', 'false') <> 'true' \
             ORDER BY created_at ASC"
        );
        let rows = sqlx::query_as::<_, TaskBindingRow>(AssertSqlSafe(sql))
            .bind(adapter_kind)
            .bind(subject_kind)
            .bind(field_value)
            .fetch_all(&self.0)
            .await?;
        Ok(rows.into_iter().map(TaskBinding::from).collect())
    }

    /// Insert or fold into the existing row, including one holding the same
    /// pull request under its other key form. In `metadata`, `bind_reason`
    /// keeps the stronger in `BindReason` order and `reply_keys` the union; a
    /// row with no `bind_reason` keeps none, rather than a later comment
    /// narrowing a pull request created before reasons were recorded.
    pub(crate) async fn upsert(&self, row: &TaskBinding) -> Result<TaskBinding, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let forms = subject_forms(&row.subject_kind, &row.subject_key);
        let stored: Option<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT subject_kind, subject_key FROM task_bindings \
             WHERE task_id = $1 AND adapter_kind = $2 AND {} \
             ORDER BY created_at ASC LIMIT 1",
            subject_match(3)
        )))
        .bind(&row.task_id)
        .bind(row.adapter_kind.as_str())
        .bind(&forms[0])
        .bind(&forms[1])
        .bind(&forms[2])
        .bind(&forms[3])
        .fetch_optional(&mut *tx)
        .await?;
        let (subject_kind, subject_key) =
            stored.unwrap_or_else(|| (row.subject_kind.clone(), row.subject_key.clone()));
        let row = sqlx::query_as::<_, TaskBindingRow>(
            r#"INSERT INTO task_bindings
               (id, task_id, adapter_kind, subject_kind, subject_key, connection_id,
                loop_id, destination_config, metadata,
                last_external_event_id, origin, created_at, last_event_at)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
               ON CONFLICT (task_id, adapter_kind, subject_kind, subject_key) DO UPDATE
               SET connection_id            = EXCLUDED.connection_id,
                   loop_id               = COALESCE(task_bindings.loop_id, EXCLUDED.loop_id),
                   destination_config      = EXCLUDED.destination_config,
                   metadata                 = task_bindings.metadata
                                              || (EXCLUDED.metadata - 'bind_reason' - 'reply_keys')
                                              || CASE
                                                   WHEN NOT task_bindings.metadata ? 'bind_reason'
                                                     OR NOT EXCLUDED.metadata ? 'bind_reason'
                                                     THEN '{}'::jsonb
                                                   WHEN (CASE EXCLUDED.metadata->>'bind_reason'
                                                           WHEN 'creator' THEN 4
                                                           WHEN 'follower' THEN 3
                                                           WHEN 'contributor' THEN 2
                                                           WHEN 'commenter' THEN 1
                                                           ELSE 0 END)
                                                      > (CASE task_bindings.metadata->>'bind_reason'
                                                           WHEN 'creator' THEN 4
                                                           WHEN 'follower' THEN 3
                                                           WHEN 'contributor' THEN 2
                                                           WHEN 'commenter' THEN 1
                                                           ELSE 0 END)
                                                     THEN jsonb_build_object('bind_reason', EXCLUDED.metadata->'bind_reason')
                                                   ELSE '{}'::jsonb
                                                 END
                                              || CASE
                                                   WHEN EXCLUDED.metadata ? 'reply_keys' THEN jsonb_build_object(
                                                     'reply_keys',
                                                     (SELECT COALESCE(jsonb_agg(DISTINCT reply_key), '[]'::jsonb)
                                                        FROM jsonb_array_elements_text(
                                                          COALESCE(task_bindings.metadata->'reply_keys', '[]'::jsonb)
                                                          || (EXCLUDED.metadata->'reply_keys')) AS reply_key))
                                                   ELSE '{}'::jsonb
                                                 END,
                   last_external_event_id   = COALESCE(EXCLUDED.last_external_event_id, task_bindings.last_external_event_id),
                   last_event_at            = GREATEST(task_bindings.last_event_at, EXCLUDED.last_event_at)
               RETURNING id,
                         task_id,
                         adapter_kind AS adapter_kind,
                         subject_kind,
                         subject_key,
                         connection_id,
                         loop_id AS loop_id,
                         destination_config AS destination_config,
                         metadata,
                         last_external_event_id AS last_external_event_id,
                         origin AS origin,
                         created_at,
                         last_event_at,
                         active,
                         deactivated_at,
                         watching"#,
        )
        .bind(&row.id)
        .bind(&row.task_id)
        .bind(row.adapter_kind.as_str())
        .bind(&subject_kind)
        .bind(&subject_key)
        .bind(&row.connection_id)
        .bind(&row.loop_id)
        .bind(&row.destination_config)
        .bind(&row.metadata)
        .bind(&row.last_external_event_id)
        .bind(&row.origin)
        .bind(row.created_at)
        .bind(row.last_event_at)
        .fetch_one(&mut *tx)
        .await?;
        // Last in the transaction: the change feeds take their counters, and a
        // writer that takes one before its own row is the deadlock the
        // ordering prevents. See `moatless_core::change_feed`.
        record_link_change(&mut tx, &row.task_id, &row.subject_kind).await?;
        record_pull_request_link(&mut tx, &row.subject_kind).await?;
        tx.commit().await?;
        Ok(TaskBinding::from(row))
    }

    /// Put the Binding joining one Task to one subject back to routing; reports
    /// whether the row changed.
    ///
    /// The `NOT active` predicate makes this idempotent: linking a pull request
    /// that is already routing answers `false` rather than re-stamping the row.
    pub(crate) async fn activate_for_subject(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let forms = subject_forms(subject_kind, subject_key);
        let changed = sqlx::query(AssertSqlSafe(format!(
            "UPDATE task_bindings \
             SET active = TRUE, deactivated_at = NULL \
             WHERE task_id = $1 AND adapter_kind = $2 AND {} AND NOT active",
            subject_match(3)
        )))
        .bind(task_id)
        .bind(adapter_kind)
        .bind(&forms[0])
        .bind(&forms[1])
        .bind(&forms[2])
        .bind(&forms[3])
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if changed {
            record_link_change(&mut tx, task_id, subject_kind).await?;
            record_pull_request_link(&mut tx, subject_kind).await?;
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// Set whether the Binding joining one Task to one subject wakes the Task;
    /// `None` when no such Binding exists, else whether the row changed.
    pub(crate) async fn set_watching_for_subject(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
        watching: bool,
    ) -> Result<Option<bool>, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let forms = subject_forms(subject_kind, subject_key);
        let previous: Option<bool> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT watching FROM task_bindings \
             WHERE task_id = $1 AND adapter_kind = $2 AND {} \
             ORDER BY created_at ASC LIMIT 1 \
             FOR UPDATE",
            subject_match(3)
        )))
        .bind(task_id)
        .bind(adapter_kind)
        .bind(&forms[0])
        .bind(&forms[1])
        .bind(&forms[2])
        .bind(&forms[3])
        .fetch_optional(&mut *tx)
        .await?;
        let Some(previous) = previous else {
            return Ok(None);
        };
        let changed = previous != watching;
        if changed {
            sqlx::query(AssertSqlSafe(format!(
                "UPDATE task_bindings SET watching = $7 \
                 WHERE task_id = $1 AND adapter_kind = $2 AND {}",
                subject_match(3)
            )))
            .bind(task_id)
            .bind(adapter_kind)
            .bind(&forms[0])
            .bind(&forms[1])
            .bind(&forms[2])
            .bind(&forms[3])
            .bind(watching)
            .execute(&mut *tx)
            .await?;
            record_link_change(&mut tx, task_id, subject_kind).await?;
        }
        tx.commit().await?;
        Ok(Some(changed))
    }

    /// Delete the Binding joining one Task to one subject; reports whether a
    /// row went. Idempotent: a second delete of the same pull request answers
    /// `false`.
    ///
    /// `inbound_message_buffer` cascades, so events held for this Binding go
    /// with it rather than reaching a Task that released the subject.
    pub(crate) async fn delete_for_subject(
        &self,
        task_id: &str,
        adapter_kind: &str,
        subject_kind: &str,
        subject_key: &str,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let forms = subject_forms(subject_kind, subject_key);
        let deleted = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM task_bindings \
             WHERE task_id = $1 AND adapter_kind = $2 AND {}",
            subject_match(3)
        )))
        .bind(task_id)
        .bind(adapter_kind)
        .bind(&forms[0])
        .bind(&forms[1])
        .bind(&forms[2])
        .bind(&forms[3])
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if deleted {
            record_link_change(&mut tx, task_id, subject_kind).await?;
            record_pull_request_link(&mut tx, subject_kind).await?;
        }
        tx.commit().await?;
        Ok(deleted)
    }

    /// Deactivate every active binding for a task — called when the task closes
    /// (a closed task is terminal, so its external listeners must stop routing
    /// inbound events). Rows are kept — see [`TaskBinding::active`].
    /// Idempotent: the `active = TRUE` predicate makes re-runs no-ops. Returns
    /// the number of bindings deactivated.
    pub(crate) async fn deactivate_by_task(&self, task_id: &str) -> Result<u64, sqlx::Error> {
        let mut tx = self.0.begin().await?;
        let kinds: Vec<String> = sqlx::query_scalar(
            "UPDATE task_bindings SET active = FALSE, deactivated_at = now() \
             WHERE task_id = $1 AND active = TRUE \
             RETURNING subject_kind",
        )
        .bind(task_id)
        .fetch_all(&mut *tx)
        .await?;
        if kinds.iter().any(|kind| is_pull_request_subject_kind(kind)) {
            moatless_core::change_feed::pull_requests::record_link_change(&mut tx).await?;
        }
        tx.commit().await?;
        Ok(kinds.len() as u64)
    }

    pub(crate) async fn touch_last_event(&self, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE task_bindings SET last_event_at = now() WHERE id = $1")
            .bind(id)
            .execute(&self.0)
            .await?;
        Ok(())
    }

    /// Merge `patch`'s top-level keys into `metadata`, replacing any it
    /// already holds.
    pub(crate) async fn merge_metadata(
        &self,
        id: &str,
        patch: &serde_json::Value,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE task_bindings SET metadata = COALESCE(metadata, '{}'::jsonb) || $2 WHERE id = $1",
        )
        .bind(id)
        .bind(patch)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// Record that this binding's thread has carried a task-provenance footer,
    /// so later replies in the same thread do not repeat it. Merges into
    /// `metadata` rather than a column, since the footer is presentation state,
    /// not part of the binding's identity.
    pub(crate) async fn mark_task_link_sent(&self, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"UPDATE task_bindings
               SET metadata = COALESCE(metadata, '{}'::jsonb) || '{"task_link_sent": true}'::jsonb
               WHERE id = $1"#,
        )
        .bind(id)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// Fetch the most recent tasks created via the given Loop. Drives from
    /// `tasks.loop_id` (not the binding table) so schedule loops, which never
    /// create a binding, are still reachable via a LEFT JOIN LATERAL yielding
    /// NULL binding columns for them.
    pub(crate) async fn find_recent_for_loop(
        &self,
        loop_id: &str,
        limit: i64,
    ) -> Result<Vec<LoopRecentTaskRow>, sqlx::Error> {
        sqlx::query_as::<_, LoopRecentTaskRow>(
            r#"SELECT t.task_id, t.short_id, t.name AS title, t.status,
                      t.created_at AS task_created_at,
                      tb.id AS binding_id, tb.adapter_kind AS adapter_kind, tb.subject_kind, tb.subject_key,
                      tb.connection_id, tb.loop_id, tb.destination_config, tb.metadata,
                      tb.last_external_event_id, tb.origin,
                      tb.created_at AS binding_created_at, tb.last_event_at
               FROM tasks t
               LEFT JOIN LATERAL (
                   SELECT id, adapter_kind, subject_kind, subject_key, connection_id,
                          loop_id, destination_config, metadata,
                          last_external_event_id, origin, created_at, last_event_at
                   FROM task_bindings
                   WHERE task_id = t.task_id AND loop_id = $1
                   ORDER BY created_at ASC
                   LIMIT 1
               ) tb ON true
               WHERE t.loop_id = $1
               ORDER BY t.created_at DESC
               LIMIT $2"#,
        )
        .bind(loop_id)
        .bind(limit)
        .fetch_all(&self.0)
        .await
    }

    /// Stamp the latest external id we've seen on this binding so context
    /// replay can skip the agent's own posts. Also bumps `last_event_at`.
    pub(crate) async fn touch_cursor(
        &self,
        id: &str,
        last_external_event_id: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"UPDATE task_bindings
               SET last_external_event_id = $2,
                   last_event_at = now()
               WHERE id = $1"#,
        )
        .bind(id)
        .bind(last_external_event_id)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// Persist the external status of a binding's connected subject (GitHub PR
    /// / Linear issue): writes the dedicated `external_status*` columns and
    /// stamps `external_status_updated_at = now()`, leaving
    /// `destination_config` untouched (which `upsert` would clobber).
    pub(crate) async fn update_external_status(
        &self,
        id: &str,
        status: Option<&str>,
        state_kind: Option<&str>,
        raw: &serde_json::Value,
    ) -> Result<(), sqlx::Error> {
        self.write_subject_state(
            id,
            SubjectState::Status {
                status,
                state_kind,
                raw,
                merge: false,
            },
        )
        .await
    }

    pub(crate) async fn merge_external_status(
        &self,
        id: &str,
        status: Option<&str>,
        state_kind: Option<&str>,
        raw: &serde_json::Value,
    ) -> Result<(), sqlx::Error> {
        self.write_subject_state(
            id,
            SubjectState::Status {
                status,
                state_kind,
                raw,
                merge: true,
            },
        )
        .await
    }

    /// Persist the PR's latest review decision (approved / `changes_requested`
    /// / …) onto a binding. Leaves the `external_status*` columns untouched.
    pub(crate) async fn update_review_decision(
        &self,
        id: &str,
        review_decision: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        self.write_subject_state(id, SubjectState::ReviewDecision(review_decision))
            .await
    }

    /// Persist the PR's mergeable state (clean / dirty / …) onto a binding.
    /// Leaves the `external_status*` columns untouched.
    pub(crate) async fn update_mergeable_state(
        &self,
        id: &str,
        mergeable_state: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        self.write_subject_state(id, SubjectState::MergeableState(mergeable_state))
            .await
    }

    /// Write `state` and, when an active pull request Binding's shown state
    /// moved, tell its readers.
    ///
    /// Compared rather than always recorded: a live read that finds nothing
    /// new must not wake every open thread, nor the re-read that wrote it.
    async fn write_subject_state(
        &self,
        id: &str,
        state: SubjectState<'_>,
    ) -> Result<(), sqlx::Error> {
        let assignments = match state {
            SubjectState::Status { merge: false, .. } => {
                "external_status = $2, external_state_kind = $3, external_status_raw = $4, \
                 external_status_updated_at = now()"
            }
            SubjectState::Status { merge: true, .. } => {
                "external_status = $2, external_state_kind = $3, \
                 external_status_raw = COALESCE(b.external_status_raw, '{}'::jsonb) || $4, \
                 external_status_updated_at = now()"
            }
            SubjectState::ReviewDecision(_) => "external_review_decision = $2",
            SubjectState::MergeableState(_) => "external_mergeable_state = $2",
        };
        let sql = format!(
            r#"WITH old AS (
                   SELECT id, external_status, external_state_kind, external_status_raw,
                          external_review_decision, external_mergeable_state
                   FROM task_bindings WHERE id = $1 FOR UPDATE
               )
               UPDATE task_bindings b SET {assignments}
               FROM old WHERE b.id = old.id
               RETURNING b.task_id,
                         b.active AND b.subject_kind IN ('{PULL_REQUEST_SUBJECT}', '{LEGACY_PULL_REQUEST_SUBJECT}') AND (
                             old.external_status IS DISTINCT FROM b.external_status
                             OR old.external_state_kind IS DISTINCT FROM b.external_state_kind
                             OR old.external_status_raw IS DISTINCT FROM b.external_status_raw
                             OR old.external_review_decision
                                 IS DISTINCT FROM b.external_review_decision
                             OR old.external_mergeable_state
                                 IS DISTINCT FROM b.external_mergeable_state
                         ) AS moved"#
        );
        let query = sqlx::query_as::<_, (String, bool)>(AssertSqlSafe(sql)).bind(id);
        let query = match state {
            SubjectState::Status {
                status,
                state_kind,
                raw,
                ..
            } => query.bind(status).bind(state_kind).bind(raw),
            SubjectState::ReviewDecision(value) | SubjectState::MergeableState(value) => {
                query.bind(value)
            }
        };
        let mut tx = self.0.begin().await?;
        let written = query.fetch_optional(&mut *tx).await?;
        if let Some((task_id, true)) = written {
            moatless_core::change_feed::pull_requests::record_host_change(&mut tx).await?;
            record_link_change(&mut tx, &task_id, PULL_REQUEST_SUBJECT).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// One write [`PgTaskBindingDao::write_subject_state`] makes.
#[derive(Clone, Copy)]
enum SubjectState<'a> {
    /// `merge` keeps the keys `raw` omits.
    Status {
        status: Option<&'a str>,
        state_kind: Option<&'a str>,
        raw: &'a serde_json::Value,
        merge: bool,
    },
    ReviewDecision(Option<&'a str>),
    MergeableState(Option<&'a str>),
}

/// The one Binding subject kind a T3 thread shows as a link.
const PULL_REQUEST_SUBJECT: &str = PULL_REQUEST_SUBJECT_KIND;
const LEGACY_PULL_REQUEST_SUBJECT: &str =
    moatless_types::pull_request_key::LEGACY_GITHUB_PR_SUBJECT_KIND;

/// Tell `task_id`'s readers that a Binding of it moved: its open thread too
/// when the Binding is a pull request link, which the thread carries.
///
/// Call last in the transaction, after the Binding's own row; see
/// [`moatless_core::change_feed`] for the order.
async fn record_link_change(
    tx: &mut sqlx::PgConnection,
    task_id: &str,
    subject_kind: &str,
) -> Result<(), sqlx::Error> {
    if is_pull_request_subject_kind(subject_kind) {
        moatless_core::change_feed::conversation::record_pull_request_change(tx, task_id).await?;
    }
    moatless_core::change_feed::listing::record_change(tx, task_id).await?;
    Ok(())
}

/// Tell `pullRequests.subscribeLinkedThreadRefreshes` that a pull request
/// gained or lost a Task: a write that changes which Tasks a Binding joins,
/// never one that only changes its subject's state or `watching`.
async fn record_pull_request_link(
    tx: &mut sqlx::PgConnection,
    subject_kind: &str,
) -> Result<(), sqlx::Error> {
    if is_pull_request_subject_kind(subject_kind) {
        moatless_core::change_feed::pull_requests::record_link_change(tx).await?;
    }
    Ok(())
}

#[cfg(all(test, feature = "db-tests"))]
mod tests {
    use chrono::Utc;
    use moatless_types::adapter::{AdapterKind, TaskBinding};
    use sqlx::PgPool;

    use super::PgTaskBindingDao;

    fn row(metadata: serde_json::Value) -> TaskBinding {
        let now = Utc::now();
        TaskBinding {
            id: format!("ts_{}", uuid::Uuid::new_v4()),
            task_id: "task-1".into(),
            adapter_kind: AdapterKind::Github,
            subject_kind: "github_pr".into(),
            subject_key: "acme/widgets#1".into(),
            connection_id: "ac_reason".into(),
            loop_id: None,
            destination_config: serde_json::json!({}),
            metadata,
            last_external_event_id: None,
            origin: "connected_thread".into(),
            created_at: now,
            last_event_at: now,
            external_status: None,
            external_state_kind: None,
            external_status_raw: None,
            external_review_decision: None,
            external_mergeable_state: None,
            external_status_updated_at: None,
            active: true,
            deactivated_at: None,
            watching: true,
        }
    }

    /// A task that commented and then created the pull request is its
    /// creator, and a later comment does not narrow it back.
    #[sqlx::test]
    async fn a_rebind_keeps_the_strongest_reason(pool: PgPool) {
        let dao = PgTaskBindingDao::new(pool);
        dao.upsert(&row(serde_json::json!({ "bind_reason": "commenter" })))
            .await
            .unwrap();
        let created = dao
            .upsert(&row(serde_json::json!({ "bind_reason": "creator" })))
            .await
            .unwrap();
        assert_eq!(created.metadata["bind_reason"], "creator");
        let commented = dao
            .upsert(&row(serde_json::json!({ "bind_reason": "commenter" })))
            .await
            .unwrap();
        assert_eq!(commented.metadata["bind_reason"], "creator");
    }

    /// A row written before reasons were recorded keeps hearing every event:
    /// its task's next comment records no reason on it.
    #[sqlx::test]
    async fn a_row_without_a_reason_is_not_narrowed_by_a_comment(pool: PgPool) {
        let dao = PgTaskBindingDao::new(pool);
        dao.upsert(&row(serde_json::json!({ "filter_user_id": null })))
            .await
            .unwrap();
        let commented = dao
            .upsert(&row(serde_json::json!({
                "bind_reason": "commenter",
                "reply_keys": ["k:1"],
            })))
            .await
            .unwrap();
        assert!(commented.metadata.get("bind_reason").is_none());
        assert_eq!(commented.metadata["reply_keys"], serde_json::json!(["k:1"]));
    }

    /// Each comment adds what a reply to it carries; none replaces another's.
    #[sqlx::test]
    async fn reply_keys_accumulate(pool: PgPool) {
        let dao = PgTaskBindingDao::new(pool);
        dao.upsert(&row(serde_json::json!({
            "bind_reason": "commenter",
            "reply_keys": ["k:1", "k:2"],
        })))
        .await
        .unwrap();
        let second = dao
            .upsert(&row(serde_json::json!({
                "bind_reason": "commenter",
                "reply_keys": ["k:2", "k:3"],
            })))
            .await
            .unwrap();
        let no_keys = dao
            .upsert(&row(serde_json::json!({ "bind_reason": "commenter" })))
            .await
            .unwrap();
        let mut keys: Vec<String> =
            serde_json::from_value(second.metadata["reply_keys"].clone()).unwrap();
        keys.sort();
        assert_eq!(keys, ["k:1", "k:2", "k:3"]);
        assert_eq!(
            no_keys.metadata["reply_keys"],
            second.metadata["reply_keys"]
        );
    }

    /// `moat gh pr create --close-task-on-close` on a task already bound to the
    /// pull request opts that row in, and a later bind without it keeps it in.
    #[sqlx::test]
    async fn a_rebind_opts_in_to_close_and_never_out(pool: PgPool) {
        let dao = PgTaskBindingDao::new(pool);
        dao.upsert(&row(serde_json::json!({ "bind_reason": "commenter" })))
            .await
            .unwrap();
        let opted_in = dao
            .upsert(&row(serde_json::json!({
                "bind_reason": "creator",
                "close_on_subject_close": true,
            })))
            .await
            .unwrap();
        assert_eq!(opted_in.metadata["close_on_subject_close"], true);
        let commented = dao
            .upsert(&row(serde_json::json!({ "bind_reason": "commenter" })))
            .await
            .unwrap();
        assert_eq!(commented.metadata["close_on_subject_close"], true);
    }

    /// A row written under `github_pr` and `owner/repo#N` answers a lookup of
    /// the `pull_request` key, and a rebind under it folds into that row.
    #[sqlx::test]
    async fn a_legacy_pull_request_row_is_found_and_kept_under_the_new_key(pool: PgPool) {
        let dao = PgTaskBindingDao::new(pool);
        let legacy = dao.upsert(&row(serde_json::json!({}))).await.unwrap();
        let new_key = "github:github.com/acme/widgets#1";
        let found = dao
            .find_by_subject("github", "pull_request", new_key)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, legacy.id);
        let mut rebound = row(serde_json::json!({ "bind_reason": "creator" }));
        rebound.subject_kind = "pull_request".into();
        rebound.subject_key = new_key.into();
        let folded = dao.upsert(&rebound).await.unwrap();
        assert_eq!(folded.id, legacy.id);
        assert_eq!(folded.subject_key, "acme/widgets#1");
        assert!(
            dao.delete_for_subject("task-1", "github", "pull_request", new_key)
                .await
                .unwrap()
        );
        assert!(
            dao.find_by_subject("github", "github_pr", "acme/widgets#1")
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Only a write that moves what a thread shows tells its readers: the
    /// live re-read a refresh triggers writes the same state back.
    #[sqlx::test]
    async fn an_unchanged_status_tells_no_reader(pool: PgPool) {
        use moatless_core::change_feed::pull_requests::host_changes;
        let dao = PgTaskBindingDao::new(pool.clone());
        let bound = dao.upsert(&row(serde_json::json!({}))).await.unwrap();
        let before = host_changes(&pool).await.unwrap();
        let raw = serde_json::json!({ "checks_state": "pending" });
        dao.update_external_status(&bound.id, Some("open"), Some("open"), &raw)
            .await
            .unwrap();
        let moved = host_changes(&pool).await.unwrap();
        assert!(moved > before);
        dao.update_external_status(&bound.id, Some("open"), Some("open"), &raw)
            .await
            .unwrap();
        assert_eq!(host_changes(&pool).await.unwrap(), moved);
        dao.update_review_decision(&bound.id, Some("approved"))
            .await
            .unwrap();
        assert!(host_changes(&pool).await.unwrap() > moved);
    }

    /// A client re-reads a pull request's linked threads on this count, so a
    /// Binding write and a Task closing count and a status refresh does not.
    /// An `upsert` counts even when it only merges into its row.
    #[sqlx::test]
    async fn binding_writes_count_as_link_changes_and_status_refreshes_do_not(pool: PgPool) {
        use moatless_core::change_feed::pull_requests::link_changes;
        let dao = PgTaskBindingDao::new(pool.clone());
        let before = link_changes(&pool).await.unwrap();
        let bound = dao.upsert(&row(serde_json::json!({}))).await.unwrap();
        let linked = link_changes(&pool).await.unwrap();
        assert!(linked > before);

        let raw = serde_json::json!({ "checks_state": "pending" });
        dao.update_external_status(&bound.id, Some("open"), Some("open"), &raw)
            .await
            .unwrap();
        assert_eq!(link_changes(&pool).await.unwrap(), linked);

        assert_eq!(dao.deactivate_by_task(&bound.task_id).await.unwrap(), 1);
        assert!(link_changes(&pool).await.unwrap() > linked);
    }
}
