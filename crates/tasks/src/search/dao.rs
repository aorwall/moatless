//! The search query: one statement over the open Tasks a viewer may read.

use sqlx::AssertSqlSafe;

use moatless_core::db::DbPool;
use moatless_types::access_control::{ScopeContext, ScopedEntity};
use moatless_types::task::TaskStatus;

use super::{SearchTerms, TaskMatch};

/// How long each statement of one search may run. A term the trigram indexes
/// cannot serve still scans every readable open Task's Messages, so without a
/// bound a slow search holds a pool connection the other reads need. A
/// cancelled search fails as [`moatless_core::db::is_statement_timeout`].
const SEARCH_STATEMENT_TIMEOUT: &str = "5s";

/// The shortest term `conversation_messages_text_trgm_idx` and
/// `task_inbox_text_trgm_idx` serve: a shorter one has no trigram, and the
/// index would answer with every row.
const TRIGRAM_MIN_CHARS: usize = 3;

/// The most Messages the index pass rechecks, readable or not, before it
/// hands the term to the Task-by-Task walk, which a common term finishes in a
/// few Tasks while rechecking every match would read most of the corpus.
const INDEXED_HIT_CAP: i64 = 1000;
pub(crate) const SEARCH_TIMEOUTS: &str = "moatless_task_search_timeouts_total";

/// A search term as a `LIKE` operand rather than a `LIKE` pattern.
///
/// `%`, `_`, and the escape character itself (`\`) are escaped, since they're
/// ordinary characters to the person typing them; every query using this must
/// declare `ESCAPE '\'` explicitly, since Postgres's default depends on
/// `standard_conforming_strings`.
pub(crate) fn escape_like(query: &str) -> String {
    let mut escaped = String::with_capacity(query.len());
    for character in query.chars() {
        if matches!(character, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// The Messages an index pass found, which the ranking reads in place of
/// every readable Task's.
#[derive(Default)]
struct Hits {
    task_ids: Vec<String>,
    message_ids: Vec<uuid::Uuid>,
}

/// The readable open Tasks, each search statement's first CTE, filtered by
/// `access`, the shared access fragment rather than a copy: a drift here is a
/// disclosure, not a missing row.
fn listed_cte(access: &str) -> String {
    let open = TaskStatus::Open.as_str();
    format!(
        r#"listed AS MATERIALIZED (
               SELECT t.task_id, t.workspace_id, t.name, t.updated_at
               FROM tasks t
               WHERE t.status = '{open}'
                 AND {access}
           )"#
    )
}

pub(crate) async fn search(
    pool: &DbPool,
    viewer: &ScopeContext,
    terms: &SearchTerms,
) -> Result<Vec<TaskMatch>, sqlx::Error> {
    let query = terms.query.as_str();
    let pattern = format!("%{}%", escape_like(query));
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(SEARCH_STATEMENT_TIMEOUT)
        .execute(&mut *tx)
        .await?;
    let result = async {
        // No Message named, so only the name match has anything to answer.
        let hits = if terms.names_only {
            Some(Hits::default())
        } else if query.chars().count() >= TRIGRAM_MIN_CHARS {
            indexed_hits(&mut tx, viewer, &pattern).await?
        } else {
            None
        };
        ranked(&mut tx, viewer, &pattern, terms, hits.as_ref()).await
    }
    .await;
    if result
        .as_ref()
        .is_err_and(moatless_core::db::is_statement_timeout)
    {
        metrics::counter!(SEARCH_TIMEOUTS).increment(1);
    }
    let rows = result?;
    tx.commit().await?;
    Ok(rows)
}

/// [`indexed_hits`]' statement: the access parameters, then pattern and cap.
/// Each source's predicate must imply its trigram index's `WHERE`, or the
/// planner scans. The inbox source keeps only Messages with no text of their
/// own, as `COALESCE(m.text, i.text)` reads them.
pub(super) fn indexed_hits_sql() -> String {
    let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "t.", 1);
    let pattern = access.next_param();
    let cap = pattern + 1;
    let listed = listed_cte(access.sql());
    // The cap sits in each source, under its join: on the outer query, a hash
    // join rechecks every match of a common term before the `LIMIT` stops it.
    // Every capped row comes back, `usable` or not, so dropped ones still count.
    format!(
        r#"WITH {listed},
           raw AS MATERIALIZED (
               SELECT m.task_id, m.uuid, i.origin IS DISTINCT FROM 'sandbox' AS kept
               FROM (
                   SELECT task_id, uuid, inbox_id
                   FROM conversation_messages
                   WHERE parent_tool_use_id IS NULL
                     AND text ILIKE ${pattern} ESCAPE '\'
                   LIMIT ${cap}
               ) m
               LEFT JOIN task_inbox i ON i.id = m.inbox_id
               UNION ALL
               SELECT m.task_id, m.uuid, m.uuid IS NOT NULL
               FROM (
                   SELECT id
                   FROM task_inbox
                   WHERE origin <> 'sandbox'
                     AND text ILIKE ${pattern} ESCAPE '\'
                   LIMIT ${cap}
               ) i
               LEFT JOIN conversation_messages m
                 ON m.inbox_id = i.id
                AND m.parent_tool_use_id IS NULL
                AND m.text IS NULL
           )
           SELECT r.task_id, r.uuid, r.kept AND t.task_id IS NOT NULL AS usable
           FROM raw r
           LEFT JOIN listed t ON t.task_id = r.task_id"#
    )
}

/// The readable open Tasks' Messages whose text contains `pattern`, found
/// through the trigram indexes. `None` when more than [`INDEXED_HIT_CAP`]
/// Messages match, readable or not.
async fn indexed_hits(
    tx: &mut sqlx::PgConnection,
    viewer: &ScopeContext,
    pattern: &str,
) -> Result<Option<Hits>, sqlx::Error> {
    let sql = indexed_hits_sql();
    let rows: Vec<(Option<String>, Option<uuid::Uuid>, bool)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(viewer.is_admin)
        .bind(&viewer.user_id)
        .bind(viewer.clearance.enforced_reach())
        .bind(viewer.clearance.enforced_isolation())
        .bind(pattern)
        .bind(INDEXED_HIT_CAP + 1)
        .fetch_all(&mut *tx)
        .await?;
    if i64::try_from(rows.len()).unwrap_or(i64::MAX) > INDEXED_HIT_CAP {
        return Ok(None);
    }
    let (mut task_ids, message_ids): (Vec<String>, Vec<uuid::Uuid>) = rows
        .into_iter()
        .filter_map(|(task_id, message_id, usable)| usable.then_some((task_id?, message_id?)))
        .unzip();
    task_ids.sort_unstable();
    task_ids.dedup();
    Ok(Some(Hits {
        task_ids,
        message_ids,
    }))
}

/// The search's answer, ranked. With `hits`, the Message sources read only
/// those Messages of those Tasks; without, every readable open Task's.
async fn ranked(
    tx: &mut sqlx::PgConnection,
    viewer: &ScopeContext,
    pattern_value: &str,
    terms: &SearchTerms,
    hits: Option<&Hits>,
) -> Result<Vec<TaskMatch>, sqlx::Error> {
    let access = moatless_core::db::access_control::access_filter(ScopedEntity::Task, "t.", 1);
    let pattern = access.next_param();
    let row_limit = pattern + 1;
    let workspaces = row_limit + 1;
    let (hit_tasks, hit_messages) = (workspaces + 1, workspaces + 2);
    let (task_filter, message_filter) = if hits.is_some() {
        (
            format!("WHERE t.task_id = ANY(${hit_tasks})"),
            format!("AND m.uuid = ANY(${hit_messages})"),
        )
    } else {
        (String::new(), String::new())
    };
    let newest_hit = |author: &str| {
        format!(
            r#"SELECT COALESCE(m.text, i.text) AS matched_text, m.created_at AS matched_at
               FROM conversation_messages m
               LEFT JOIN task_inbox i ON i.id = m.inbox_id
               WHERE m.task_id = t.task_id
                 {message_filter}
                 AND m.author {author}
                 -- Subagent rows are never rendered inline and would
                 -- otherwise be the bulk of what a long conversation matches.
                 AND m.parent_tool_use_id IS NULL
                 -- A sandbox wake is in no conversation to jump to.
                 AND i.origin IS DISTINCT FROM 'sandbox'
                 -- Withdrawn from the queue, so no conversation shows it.
                 AND i.status IS DISTINCT FROM 'cancelled'
                 AND COALESCE(m.text, i.text) ILIKE ${pattern} ESCAPE '\'
               ORDER BY m.created_at DESC
               LIMIT 1"#
        )
    };
    let (person_hit, agent_hit) = (newest_hit("= 'user'"), newest_hit("<> 'user'"));
    let listed = listed_cte(&format!(
        "{} AND (${workspaces}::text[] IS NULL OR t.workspace_id = ANY(${workspaces}))",
        access.sql()
    ));
    // Each source is walked Task by Task in the final order and stops at
    // `limit` Tasks, rather than matching every Message and ranking them all:
    // a common term then reads a few Tasks, where ranking every match sorted
    // the whole corpus past the statement timeout. A source cut short only
    // drops Tasks the sources above it already push past `limit`.
    let sql = format!(
        r#"WITH {listed},
           person AS MATERIALIZED (
               SELECT t.task_id, t.workspace_id, t.updated_at, hit.matched_text, hit.matched_at
               FROM listed t
               CROSS JOIN LATERAL ({person_hit}) hit
               {task_filter}
               ORDER BY t.updated_at DESC NULLS LAST, t.task_id ASC
               LIMIT ${row_limit}
           ),
           agent AS MATERIALIZED (
               SELECT t.task_id, t.workspace_id, t.updated_at, hit.matched_text, hit.matched_at
               FROM listed t
               CROSS JOIN LATERAL ({agent_hit}) hit
               WHERE (SELECT count(*) FROM person) < ${row_limit}
                 AND NOT EXISTS (SELECT 1 FROM person p WHERE p.task_id = t.task_id)
                 {agent_task_filter}
               ORDER BY t.updated_at DESC NULLS LAST, t.task_id ASC
               LIMIT ${row_limit}
           ),
           matched AS (
               SELECT task_id, workspace_id, true AS from_user, matched_text, matched_at,
                      updated_at, 0 AS rank
               FROM person
               UNION ALL
               SELECT task_id, workspace_id, false, matched_text, matched_at, updated_at, 1
               FROM agent
               UNION ALL
               -- A name match, which the reference server has no equivalent
               -- of. `tasks.name` is Moatless's own handle for a Task and is
               -- often the only text a person remembers; it ranks below both
               -- Message sources because a Message match is the more
               -- specific answer about the same Task.
               SELECT t.task_id, t.workspace_id, true, t.name, NULL::timestamptz, t.updated_at, 2
               FROM listed t
               WHERE t.name ILIKE ${pattern} ESCAPE '\'
                 AND NOT EXISTS (SELECT 1 FROM person p WHERE p.task_id = t.task_id)
                 AND NOT EXISTS (SELECT 1 FROM agent a WHERE a.task_id = t.task_id)
           )
           SELECT task_id, workspace_id, from_user, matched_text, matched_at
           FROM matched
           ORDER BY rank ASC, updated_at DESC NULLS LAST, task_id ASC
           LIMIT ${row_limit}"#,
        agent_task_filter = task_filter.replacen("WHERE", "AND", 1),
    );

    let mut statement = sqlx::query_as::<_, TaskMatch>(AssertSqlSafe(sql))
        .bind(viewer.is_admin)
        .bind(&viewer.user_id)
        .bind(viewer.clearance.enforced_reach())
        .bind(viewer.clearance.enforced_isolation())
        .bind(pattern_value)
        .bind(terms.limit)
        .bind(terms.workspace_ids.as_deref());
    if let Some(hits) = hits {
        statement = statement.bind(&hits.task_ids).bind(&hits.message_ids);
    }
    statement.fetch_all(&mut *tx).await
}
