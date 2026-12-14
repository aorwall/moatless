//! PostgreSQL tests for the memory store.

use sqlx::PgPool;

use super::{MemoryDao, PgMemoryDao};
use crate::memory::models::{
    AdminListFilter, ChangedSince, ClaimOutcome, Deleter, ListFilter, MemoryEntryRow, PutEntry,
    PutOutcome, ScopeRef, TtlChange, Writer,
};
use crate::record_access::StoredLabel;
use crate::task::test_support::seed_bare_task;
use moatless_types::access_control::{Clearance, Isolation, SandboxClearance};
use moatless_types::memory::MemoryScope;

fn loop_scope() -> ScopeRef {
    ScopeRef {
        scope: MemoryScope::Loop,
        id: "loop-1".to_string(),
    }
}

fn workspace_scope() -> ScopeRef {
    ScopeRef {
        scope: MemoryScope::Workspace,
        id: "ws-1".to_string(),
    }
}

fn writer(task_id: &str) -> Writer {
    Writer {
        task_id: task_id.to_string(),
        loop_id: Some("loop-1".to_string()),
        user_id: "user-1".to_string(),
        label: StoredLabel::unresolved(),
    }
}

fn entry(key: &str, summary: Option<&str>, body: Option<&str>) -> PutEntry {
    PutEntry {
        scope: loop_scope(),
        key: key.to_string(),
        summary: summary.map(str::to_string),
        body: body.map(str::to_string),
        data: None,
        tags: None,
        citations: None,
        ttl: TtlChange::Keep,
        stale_after_seconds: None,
        if_version: None,
        writer: writer("task-1"),
    }
}

async fn written(dao: &PgMemoryDao, put: &PutEntry) -> crate::memory::models::MemoryEntryRow {
    match dao.put(put).await.expect("put") {
        PutOutcome::Written(row) => *row,
        other => panic!("expected a write, got {other:?}"),
    }
}

#[sqlx::test]
async fn a_put_creates_then_patches_and_bumps_the_version(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    let first = written(&dao, &entry("ci:flaky", Some("retry once"), Some("v1"))).await;
    assert_eq!(first.version, 1);
    assert!(
        first.expires_at.is_some(),
        "a new entry gets the default TTL"
    );

    let second = written(&dao, &entry("ci:flaky", None, Some("v2"))).await;
    assert_eq!(second.version, 2);
    assert_eq!(second.summary, "retry once", "an omitted summary is kept");
    assert_eq!(second.body, "v2");

    let log = dao.log(&first.entry_id, 10).await.expect("log");
    assert_eq!(
        log.iter().map(|e| e.version).collect::<Vec<_>>(),
        vec![2, 1]
    );
}

#[sqlx::test]
async fn the_creator_is_kept_when_another_task_updates_the_entry(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    written(&dao, &entry("state", Some("s"), Some("v1"))).await;
    let mut update = entry("state", None, Some("v2"));
    update.writer = Writer {
        task_id: "task-2".to_string(),
        loop_id: None,
        user_id: "user-2".to_string(),
        label: StoredLabel::unresolved(),
    };
    let row = written(&dao, &update).await;
    assert_eq!(row.updated_by_task_id.as_deref(), Some("task-2"));
    assert_eq!(
        (
            row.created_by_task_id.as_deref(),
            row.created_by_loop_id.as_deref(),
            row.created_by_user_id.as_deref()
        ),
        (Some("task-1"), Some("loop-1"), Some("user-1"))
    );
}

#[sqlx::test]
async fn a_new_key_without_a_summary_is_refused(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    let outcome = dao.put(&entry("a", None, Some("x"))).await.expect("put");
    assert!(matches!(outcome, PutOutcome::SummaryRequired));
}

#[sqlx::test]
async fn if_version_guards_the_write(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    let mut create = entry("a", Some("s"), None);
    create.if_version = Some(0);
    written(&dao, &create).await;

    let again = dao.put(&create).await.expect("put");
    assert!(matches!(
        again,
        PutOutcome::VersionMismatch { current: Some(1) }
    ));

    let mut stale = entry("a", None, Some("x"));
    stale.if_version = Some(5);
    let outcome = dao.put(&stale).await.expect("put");
    assert!(matches!(
        outcome,
        PutOutcome::VersionMismatch { current: Some(1) }
    ));
}

#[sqlx::test]
async fn reads_cover_only_the_scopes_given(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    written(&dao, &entry("a", Some("in loop"), None)).await;
    let mut other = entry("a", Some("in workspace"), None);
    other.scope = workspace_scope();
    written(&dao, &other).await;

    let found = dao.find(&[loop_scope()], "a").await.expect("find");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].summary, "in loop");

    let both = dao
        .find(&[loop_scope(), workspace_scope()], "a")
        .await
        .expect("find");
    assert_eq!(both.len(), 2);
}

#[sqlx::test]
async fn list_filters_by_prefix_and_search_matches_bodies(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    written(
        &dao,
        &entry("triage:SP-1", Some("first"), Some("the flaky checkout")),
    )
    .await;
    written(&dao, &entry("triage:SP-2", Some("second"), None)).await;
    written(&dao, &entry("ci:runner", Some("runner"), None)).await;

    let filter = ListFilter {
        prefix: Some("triage:".to_string()),
        limit: 10,
        ..ListFilter::default()
    };
    let listed = dao
        .list(&[loop_scope()], &filter, &Clearance::Unnarrowed)
        .await
        .expect("list");
    assert_eq!(listed.len(), 2);

    let hits = dao
        .search(&[loop_scope()], "checkout", 10, &Clearance::Unnarrowed)
        .await
        .expect("search");
    assert_eq!(
        hits.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
        vec!["triage:SP-1"]
    );

    let preloaded = dao
        .preload(
            &[loop_scope()],
            &["ci:runner".to_string()],
            &["triage:".to_string()],
            None,
            10,
            &Clearance::Unnarrowed,
        )
        .await
        .expect("preload");
    assert_eq!(preloaded.len(), 3);
}

#[sqlx::test]
async fn a_changed_preload_skips_older_entries_and_the_readers_own_writes(pool: PgPool) {
    let dao = PgMemoryDao(pool.clone());
    written(&dao, &entry("triage:old", Some("old"), None)).await;
    sqlx::query("UPDATE memory_entries SET updated_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .expect("age");
    let since = chrono::Utc::now() - chrono::Duration::minutes(1);
    written(&dao, &entry("triage:mine", Some("mine"), None)).await;
    let mut theirs = entry("triage:theirs", Some("theirs"), None);
    theirs.writer = writer("task-2");
    written(&dao, &theirs).await;

    let changed = ChangedSince {
        since,
        reader_task_id: "task-1".to_string(),
    };
    let rows = dao
        .preload(
            &[loop_scope()],
            &[],
            &["triage:".to_string()],
            Some(changed),
            10,
            &Clearance::Unnarrowed,
        )
        .await
        .expect("preload");
    assert_eq!(
        rows.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
        vec!["triage:theirs"]
    );
}

#[sqlx::test]
async fn a_staged_seen_time_counts_only_once_committed(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    let first = chrono::Utc::now() - chrono::Duration::minutes(2);
    let retried = chrono::Utc::now() - chrono::Duration::minutes(1);

    dao.commit_seen("task-1").await.expect("commit nothing");
    assert_eq!(dao.seen_at("task-1").await.expect("read").seen_at, None);

    dao.stage_seen("task-1", Some(first)).await.expect("stage");
    assert_eq!(dao.seen_at("task-1").await.expect("read").seen_at, None);
    dao.stage_seen("task-1", Some(retried))
        .await
        .expect("restage");
    dao.commit_seen("task-1").await.expect("commit");
    let seen = dao.seen_at("task-1").await.expect("read").seen_at;
    assert_eq!(
        seen.map(|t| t.timestamp_micros()),
        Some(retried.timestamp_micros())
    );

    dao.stage_seen("task-1", Some(chrono::Utc::now()))
        .await
        .expect("stage");
    dao.stage_seen("task-1", None).await.expect("clear");
    dao.commit_seen("task-1").await.expect("commit cleared");
    assert_eq!(
        dao.seen_at("task-1")
            .await
            .expect("read")
            .seen_at
            .map(|t| t.timestamp_micros()),
        Some(retried.timestamp_micros())
    );
}

#[sqlx::test]
async fn an_expired_entry_reads_as_absent_and_a_put_restarts_it(pool: PgPool) {
    let dao = PgMemoryDao(pool.clone());
    let row = written(&dao, &entry("a", Some("old"), Some("old body"))).await;
    sqlx::query("UPDATE memory_entries SET expires_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .expect("expire");

    assert!(
        dao.find(&[loop_scope()], "a")
            .await
            .expect("find")
            .is_empty()
    );

    let outcome = dao.put(&entry("a", None, Some("x"))).await.expect("put");
    assert!(
        matches!(outcome, PutOutcome::SummaryRequired),
        "an expired entry is gone, so the put is a create"
    );
    let fresh = written(&dao, &entry("a", Some("new"), None)).await;
    assert_eq!(fresh.version, 1);
    assert_ne!(fresh.entry_id, row.entry_id);
}

#[sqlx::test]
async fn no_expiry_clears_the_deadline_and_verify_renews_it(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    let mut forever = entry("a", Some("s"), None);
    forever.ttl = TtlChange::NoExpiry;
    let row = written(&dao, &forever).await;
    assert!(row.expires_at.is_none());

    let mut timed = entry("b", Some("s"), None);
    timed.ttl = TtlChange::Set(60);
    let row = written(&dao, &timed).await;
    let verified = dao
        .verify(&row.entry_id, &writer("task-1"))
        .await
        .expect("verify")
        .expect("entry");
    assert!(verified.verified_at.is_some());
    assert!(verified.expires_at >= row.expires_at);
}

#[sqlx::test]
async fn a_claim_holds_against_open_tasks_only(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    seed_bare_task(&pool, "task-2", "open").await;
    let dao = PgMemoryDao(pool.clone());
    let row = written(&dao, &entry("triage:SP-1", Some("s"), None)).await;

    let first = dao
        .claim(&row.entry_id, 3600, &writer("task-1"))
        .await
        .expect("claim");
    assert!(matches!(first, Some(ClaimOutcome::Claimed(_))));
    let second = dao
        .claim(&row.entry_id, 3600, &writer("task-2"))
        .await
        .expect("claim");
    assert!(matches!(second, Some(ClaimOutcome::HeldBy(holder)) if holder == "task-1"));

    sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = 'task-1'")
        .execute(&pool)
        .await
        .expect("close");
    let third = dao
        .claim(&row.entry_id, 3600, &writer("task-2"))
        .await
        .expect("claim");
    assert!(matches!(third, Some(ClaimOutcome::Claimed(_))));

    assert!(
        !dao.release(&row.entry_id, &writer("task-1"))
            .await
            .expect("release")
    );
    assert!(
        dao.release(&row.entry_id, &writer("task-2"))
            .await
            .expect("release")
    );
}

#[sqlx::test]
async fn reads_are_recorded_once_per_version(pool: PgPool) {
    let dao = PgMemoryDao(pool.clone());
    let row = written(&dao, &entry("a", Some("s"), None)).await;
    let reads = [(row.entry_id.clone(), 1)];
    dao.record_reads("task-1", &reads).await.expect("read");
    dao.record_reads("task-1", &reads)
        .await
        .expect("read again");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memory_reads")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(count, 1);
}

#[sqlx::test]
async fn delete_removes_the_entry_and_its_history(pool: PgPool) {
    let dao = PgMemoryDao(pool.clone());
    let row = written(&dao, &entry("a", Some("s"), None)).await;
    assert!(dao.delete(&row.entry_id).await.expect("delete"));
    assert!(!dao.delete(&row.entry_id).await.expect("delete again"));
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memory_events")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(events, 0);
}

/// `op`, `version`, `text`, `task_id`, `user_id`.
type DeleteEvent = (String, i32, Option<String>, Option<String>, Option<String>);

fn admin(task_id: Option<&str>) -> Deleter {
    Deleter {
        user_id: "admin-1".to_string(),
        task_id: task_id.map(str::to_string),
    }
}

#[sqlx::test]
async fn an_admin_delete_reaches_any_scope_and_leaves_one_delete_event(pool: PgPool) {
    let dao = PgMemoryDao(pool.clone());
    let kept = written(&dao, &entry("a", Some("s"), None)).await;
    let mut other = entry("a", Some("s"), None);
    other.scope = workspace_scope();
    let gone = written(&dao, &other).await;
    dao.append(&gone.entry_id, "note", &writer("task-1"))
        .await
        .expect("append");

    assert!(
        dao.delete_by_admin(&gone.entry_id, &admin(Some("task-9")))
            .await
            .expect("delete")
    );
    assert!(
        !dao.delete_by_admin(&gone.entry_id, &admin(None))
            .await
            .expect("delete again")
    );

    let ids: Vec<String> = sqlx::query_scalar("SELECT entry_id FROM memory_entries")
        .fetch_all(&pool)
        .await
        .expect("entries");
    assert_eq!(ids, vec![kept.entry_id]);
    let events: Vec<DeleteEvent> = sqlx::query_as(
        "SELECT op, version, text, task_id, user_id FROM memory_events WHERE entry_id = $1",
    )
    .bind(&gone.entry_id)
    .fetch_all(&pool)
    .await
    .expect("events");
    assert_eq!(
        events,
        vec![(
            "delete".to_string(),
            1,
            Some("workspace ws-1 a".to_string()),
            Some("task-9".to_string()),
            Some("admin-1".to_string()),
        )],
        "the history goes and one event names who deleted what"
    );
}

#[sqlx::test]
async fn the_sweep_keeps_a_delete_event_until_deleted_for_passes(pool: PgPool) {
    let dao = PgMemoryDao(pool.clone());
    for key in ["recent", "old"] {
        let row = written(&dao, &entry(key, Some("s"), None)).await;
        dao.delete_by_admin(&row.entry_id, &admin(None))
            .await
            .expect("delete");
    }
    sqlx::query(
        "UPDATE memory_events SET created_at = now() - interval '91 days' \
         WHERE text LIKE '% old'",
    )
    .execute(&pool)
    .await
    .expect("age");

    let deleted = dao
        .sweep(
            std::time::Duration::from_hours(7 * 24),
            std::time::Duration::from_hours(90 * 24),
            100,
        )
        .await
        .expect("sweep");

    assert_eq!(deleted, 1);
    let left: Vec<String> = sqlx::query_scalar("SELECT text FROM memory_events")
        .fetch_all(&pool)
        .await
        .expect("events");
    assert_eq!(left, vec!["loop loop-1 recent".to_string()]);
}

fn labelled(task_id: &str, sealed_profile: Option<&str>) -> StoredLabel {
    StoredLabel {
        writer_task_id: Some(task_id.to_string()),
        sealed_profile: sealed_profile.map(str::to_string),
    }
}

/// Each write keeps the narrower of the entry's label and its own, and one
/// Sealed on another profile is refused.
#[sqlx::test]
async fn an_entry_narrows_to_its_writers_labels(pool: PgPool) {
    seed_bare_task(&pool, "task-sealed", "open").await;
    seed_bare_task(&pool, "task-open", "open").await;
    let dao = PgMemoryDao(pool);
    let sealed = labelled("task-sealed", Some("prod"));
    let mut put = entry("k", Some("s"), Some("v1"));
    put.writer = Writer {
        label: sealed.clone(),
        ..writer("task-sealed")
    };
    assert_eq!(written(&dao, &put).await.label, sealed);

    put.writer = Writer {
        label: labelled("task-open", None),
        ..writer("task-open")
    };
    let row = written(&dao, &put).await;
    assert_eq!(row.label, labelled("task-open", Some("prod")));

    put.writer = Writer {
        label: labelled("task-open", Some("staging")),
        ..writer("task-open")
    };
    assert!(matches!(
        dao.put(&put).await.unwrap(),
        PutOutcome::SealedElsewhere
    ));

    let appender = |label| Writer {
        label,
        ..writer("task-sealed")
    };
    let row = dao
        .append(&row.entry_id, "more", &appender(sealed.clone()))
        .await
        .unwrap()
        .expect("appended");
    assert_eq!(row.label, sealed);
    let refused = dao
        .append(
            &row.entry_id,
            "more",
            &appender(labelled("task-sealed", Some("staging"))),
        )
        .await
        .unwrap();
    assert!(refused.is_none());
}

#[sqlx::test]
async fn a_write_with_no_resolved_label_stays_unresolved(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgMemoryDao(pool);
    let row = written(&dao, &entry("k", Some("s"), Some("v1"))).await;
    assert_eq!(row.label, StoredLabel::unresolved());
}

/// The clearance narrows in SQL, before the limit: a hidden entry takes no
/// slot of an enforced Sandbox's page.
#[sqlx::test]
async fn a_hidden_entry_takes_no_slot_before_the_limit(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgMemoryDao(pool);
    let mut readable = entry("triage:z", Some("readable"), None);
    readable.writer = Writer {
        label: labelled("task-1", None),
        ..writer("task-1")
    };
    written(&dao, &readable).await;
    written(&dao, &entry("triage:0", Some("hidden"), Some("hidden"))).await;
    let sandbox = Clearance::Sandbox(SandboxClearance {
        sandbox_id: "task-1".to_string(),
        isolation: Isolation::Trusted,
        reach: Some(std::sync::Arc::from(vec!["task-1".to_string()])),
        feedback_handle: false,
        handles_all_feedback: false,
        enforced: true,
        trusted_senders: Default::default(),
    });
    let filter = ListFilter {
        limit: 1,
        ..ListFilter::default()
    };
    let keys = |rows: Vec<MemoryEntryRow>| rows.into_iter().map(|r| r.key).collect::<Vec<_>>();
    let listed = dao.list(&[loop_scope()], &filter, &sandbox.clone()).await;
    assert_eq!(keys(listed.expect("list")), ["triage:z"]);
    let found = dao
        .search(&[loop_scope()], "readable or hidden", 1, &sandbox.clone())
        .await;
    assert_eq!(keys(found.expect("search")), ["triage:z"]);
    let preloaded = dao
        .preload(
            &[loop_scope()],
            &[],
            &["triage:".to_string()],
            None,
            1,
            &sandbox,
        )
        .await;
    assert_eq!(keys(preloaded.expect("preload")), ["triage:z"]);
}

/// A Sealed row is read by every Sandbox Sealed on its profile, whoever
/// wrote it, and by no other.
#[sqlx::test]
async fn a_sealed_row_is_read_from_its_profile_whoever_wrote_it(pool: PgPool) {
    seed_bare_task(&pool, "run-1", "open").await;
    seed_bare_task(&pool, "run-2", "open").await;
    let dao = PgMemoryDao(pool);
    let mut earlier = entry("triage:a", Some("from run 1"), None);
    earlier.writer = Writer {
        label: labelled("run-1", Some("obs")),
        ..writer("run-1")
    };
    written(&dao, &earlier).await;
    let run_2 = |isolation| {
        Clearance::Sandbox(SandboxClearance {
            sandbox_id: "run-2".to_string(),
            isolation,
            reach: Some(std::sync::Arc::from(vec!["run-2".to_string()])),
            feedback_handle: false,
            handles_all_feedback: false,
            enforced: true,
            trusted_senders: Default::default(),
        })
    };
    let filter = ListFilter {
        limit: 10,
        ..ListFilter::default()
    };
    let sealed = |profile: &str| Isolation::Sealed {
        profile: profile.to_string(),
    };
    for (isolation, read) in [
        (sealed("obs"), 1),
        (sealed("other"), 0),
        (Isolation::Trusted, 0),
    ] {
        let listed = dao
            .list(&[loop_scope()], &filter, &run_2(isolation.clone()))
            .await
            .expect("list");
        assert_eq!(listed.len(), read, "{isolation:?}");
    }
}

#[sqlx::test]
async fn the_admin_listing_spans_scopes_and_counts_reads(pool: PgPool) {
    let dao = PgMemoryDao(pool);
    let in_loop = written(&dao, &entry("a", Some("in loop"), None)).await;
    let mut other = entry("b", Some("in workspace"), None);
    other.scope = workspace_scope();
    written(&dao, &other).await;
    let reads = [(in_loop.entry_id.clone(), 1)];
    dao.record_reads("task-1", &reads).await.expect("read");
    dao.record_reads("task-2", &reads).await.expect("read");
    let listed = [in_loop.entry_id.clone()];
    dao.record_listings("task-1", &listed).await.expect("list");
    dao.record_listings("task-1", &listed)
        .await
        .expect("list again");

    let everything = AdminListFilter {
        list: ListFilter {
            limit: 10,
            ..ListFilter::default()
        },
        ..AdminListFilter::default()
    };
    let all = dao
        .list_all(&everything, &Clearance::Unnarrowed)
        .await
        .expect("list all");
    let mut seen: Vec<(&str, i64, i64)> = all
        .iter()
        .map(|r| (r.entry.scope_id.as_str(), r.reads, r.listings))
        .collect();
    seen.sort_unstable();
    assert_eq!(seen, vec![("loop-1", 2, 1), ("ws-1", 0, 0)]);

    let one_loop = AdminListFilter {
        scope: Some(MemoryScope::Loop),
        scope_id: Some("loop-1".to_string()),
        ..everything.clone()
    };
    let narrowed = dao
        .list_all(&one_loop, &Clearance::Unnarrowed)
        .await
        .expect("list one loop");
    assert_eq!(narrowed.len(), 1);
    assert_eq!(narrowed[0].entry.key, "a");

    let past_the_end = AdminListFilter {
        offset: 2,
        ..everything
    };
    let none = dao
        .list_all(&past_the_end, &Clearance::Unnarrowed)
        .await
        .expect("offset");
    assert!(none.is_empty());
}

#[sqlx::test]
async fn an_unchanged_put_renews_the_expiry_and_keeps_the_version(pool: PgPool) {
    let dao = PgMemoryDao(pool.clone());
    let mut put = entry("status", Some("s"), Some("same"));
    put.ttl = TtlChange::Set(60);
    let first = written(&dao, &put).await;
    sqlx::query("UPDATE memory_entries SET expires_at = now() + interval '1 second'")
        .execute(&pool)
        .await
        .expect("age");

    let again = written(&dao, &put).await;
    assert_eq!(again.version, 1);
    assert_eq!(again.updated_at, first.updated_at);
    assert!(again.expires_at > first.expires_at, "the expiry is renewed");
    assert_eq!(dao.log(&first.entry_id, 10).await.expect("log").len(), 1);

    let mut longer = put.clone();
    longer.ttl = TtlChange::Set(120);
    assert_eq!(
        written(&dao, &longer).await.version,
        2,
        "a new TTL is a change"
    );
}

/// A claim marker as `writable_entry_or_create` makes one: summary = key.
async fn claimed_marker(dao: &PgMemoryDao, key: &str) -> MemoryEntryRow {
    let row = written(dao, &entry(key, Some(key), None)).await;
    let claimed = dao
        .claim(&row.entry_id, 3600, &writer("task-1"))
        .await
        .expect("claim");
    assert!(matches!(claimed, Some(ClaimOutcome::Claimed(_))));
    row
}

#[sqlx::test]
async fn releasing_an_empty_claim_marker_deletes_it(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    let dao = PgMemoryDao(pool);
    let empty = claimed_marker(&dao, "ticket:SP-1").await;
    let filled = claimed_marker(&dao, "ticket:SP-2").await;
    dao.append(&filled.entry_id, "picked up", &writer("task-1"))
        .await
        .expect("append");

    for row in [&empty, &filled] {
        assert!(
            dao.release(&row.entry_id, &writer("task-1"))
                .await
                .expect("release")
        );
    }
    assert!(
        dao.find(&[loop_scope()], "ticket:SP-1")
            .await
            .expect("find")
            .is_empty()
    );
    assert_eq!(
        dao.find(&[loop_scope()], "ticket:SP-2")
            .await
            .expect("find")
            .len(),
        1,
        "an appended marker holds a record"
    );
}

#[sqlx::test]
async fn the_sweep_deletes_only_rows_nothing_reads(pool: PgPool) {
    seed_bare_task(&pool, "task-1", "open").await;
    seed_bare_task(&pool, "task-old", "closed").await;
    seed_bare_task(&pool, "task-recent", "closed").await;
    sqlx::query(
        "UPDATE tasks SET closed_at = now() - CASE task_id \
             WHEN 'task-old' THEN interval '8 days' ELSE interval '1 day' END \
         WHERE status = 'closed'",
    )
    .execute(&pool)
    .await
    .expect("close");
    let dao = PgMemoryDao(pool.clone());

    written(&dao, &entry("expired", Some("s"), None)).await;
    written(&dao, &entry("kept", Some("s"), None)).await;
    let marker = claimed_marker(&dao, "ticket:SP-1").await;
    for task_id in ["task-old", "task-recent", "task-deleted"] {
        let mut own = entry("scratch", Some("s"), None);
        own.scope = ScopeRef {
            scope: MemoryScope::Task,
            id: task_id.to_string(),
        };
        written(&dao, &own).await;
        dao.stage_seen(task_id, None).await.expect("stage");
    }
    sqlx::query(
        "UPDATE memory_entries SET expires_at = now() - interval '1 second' WHERE key = 'expired'",
    )
    .execute(&pool)
    .await
    .expect("expire");
    sqlx::query("UPDATE memory_entries SET claim_expires_at = now() WHERE entry_id = $1")
        .bind(&marker.entry_id)
        .execute(&pool)
        .await
        .expect("lapse claim");

    let deleted = dao
        .sweep(
            std::time::Duration::from_hours(7 * 24),
            std::time::Duration::from_hours(90 * 24),
            100,
        )
        .await
        .expect("sweep");

    assert_eq!(
        deleted, 11,
        "six entries, task-deleted's without a tasks row, and their five events"
    );
    let orphaned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM memory_events ev \
         WHERE NOT EXISTS (SELECT 1 FROM memory_entries e WHERE e.entry_id = ev.entry_id)",
    )
    .fetch_one(&pool)
    .await
    .expect("orphans");
    assert_eq!(orphaned, 0);
    let keys: Vec<(String, String)> =
        sqlx::query_as("SELECT key, scope_id FROM memory_entries ORDER BY key, scope_id")
            .fetch_all(&pool)
            .await
            .expect("keys");
    assert_eq!(
        keys,
        vec![
            ("kept".to_string(), "loop-1".to_string()),
            ("scratch".to_string(), "task-recent".to_string()),
        ]
    );
    let seen: Vec<String> = sqlx::query_scalar("SELECT task_id FROM memory_seen")
        .fetch_all(&pool)
        .await
        .expect("seen");
    assert_eq!(seen, vec!["task-recent".to_string()]);
}
