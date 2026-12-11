use std::sync::Arc;

use chrono::{TimeZone, Utc};

use super::*;
use crate::memory::dao::MockMemoryDao;
use crate::memory::models::{ScopeRef, SeenAt};
use crate::task::models::Task;
use crate::task::test_support::make_task_row;
use moatless_types::access_control::ScopeContext;
use moatless_types::memory::MemoryScope;
use moatless_workspace_ports::{MockRepositoryReader, MockWorkspaceResolver};

fn row(key: &str, scope: &str, stale: bool) -> MemoryEntryRow {
    let at = Utc
        .with_ymd_and_hms(2026, 10, 1, 12, 0, 0)
        .single()
        .unwrap_or_default();
    MemoryEntryRow {
        entry_id: format!("e-{key}"),
        scope_kind: scope.to_string(),
        scope_id: "s".to_string(),
        key: key.to_string(),
        summary: format!("about {key}"),
        body: "the body is never listed".to_string(),
        data: None,
        tags: Vec::new(),
        citations: Vec::new(),
        version: 1,
        ttl_seconds: None,
        expires_at: None,
        stale_after_seconds: None,
        verified_at: None,
        claimed_by_task_id: None,
        claim_expires_at: None,
        updated_by_task_id: None,
        created_by_task_id: None,
        created_by_loop_id: None,
        created_by_user_id: None,
        created_at: at,
        updated_at: at,
        label: crate::record_access::StoredLabel::unresolved(),
        stale,
    }
}

#[test]
fn patterns_ending_in_a_star_become_prefixes() {
    let (keys, prefixes) = split_patterns(&["ci:flaky".to_string(), "triage:*".to_string()]);
    assert_eq!(keys, vec!["ci:flaky"]);
    assert_eq!(prefixes, vec!["triage:"]);
}

#[test]
fn the_index_lists_summaries_and_never_bodies() {
    let index = render(
        INDEX_HEADER,
        &[
            row("ci:flaky", "loop", false),
            row("ci:old", "workspace", true),
        ],
    )
    .unwrap_or_default();
    assert!(
        index.contains("- ci:flaky (loop, 2026-10-01): about ci:flaky"),
        "{index}"
    );
    assert!(
        index.contains("- ci:old (workspace, 2026-10-01, STALE): about ci:old"),
        "{index}"
    );
    assert!(index.contains("moat memory get <key>"));
    assert!(!index.contains("the body is never listed"));
}

#[test]
fn nothing_matching_renders_no_index() {
    assert!(render(INDEX_HEADER, &[]).is_none());
}

#[test]
fn the_index_stops_at_its_cap_and_says_more_match() {
    let rows: Vec<_> = (0..=MAX_PRELOAD_ENTRIES)
        .map(|i| row(&format!("k{i}"), "loop", false))
        .collect();
    let index = render(INDEX_HEADER, &rows).unwrap_or_default();
    assert_eq!(index.matches("\n- k").count(), MAX_PRELOAD_ENTRIES);
    assert!(index.contains("More entries match"));
}

fn memories(store: MockMemoryDao) -> Memories {
    Memories::new(
        Arc::new(store),
        Arc::new(MockRepositoryReader::new()),
        Arc::new(MockWorkspaceResolver::new()),
    )
}

fn preloading_task() -> Task {
    let mut task = make_task_row("task-1", "user-1");
    task.loop_id = Some("loop-1".to_string());
    task.memory_preload = vec!["ci:flaky".to_string(), "triage:*".to_string()];
    task
}

fn reader() -> ScopeContext {
    ScopeContext::user("user-1")
}

fn seen(read_at: chrono::DateTime<Utc>, seen_at: Option<chrono::DateTime<Utc>>) -> SeenAt {
    SeenAt { read_at, seen_at }
}

#[tokio::test]
async fn changes_ask_only_for_what_another_task_wrote_since_the_seen_time() {
    let since = Utc::now();
    let mut store = MockMemoryDao::new();
    store
        .expect_seen_at()
        .returning(move |_| Ok(seen(since, Some(since))));
    store
        .expect_preload()
        .withf(move |scopes, keys, prefixes, changed, _, _| {
            scopes
                == [ScopeRef {
                    scope: MemoryScope::Loop,
                    id: "loop-1".to_string(),
                }]
                && keys == ["ci:flaky"]
                && prefixes == ["triage:"]
                && changed
                    .as_ref()
                    .is_some_and(|c| c.since == since && c.reader_task_id == "task-1")
        })
        .returning(|_, _, _, _, _, _| Ok(vec![row("triage:SP-1", "loop", false)]));

    let read = preload_changes(&memories(store), &preloading_task(), true, &reader())
        .await
        .expect("read");
    let note = read.note.unwrap_or_default();
    assert!(
        note.starts_with("## Memory updated since your last turn"),
        "{note}"
    );
    assert!(note.contains("- triage:SP-1 (loop, 2026-10-01): about triage:SP-1"));
    assert_eq!(read.read_at, Some(since));
}

/// No `expect_preload`: a task whose seen time was never committed has no
/// baseline to report against, and a fresh session needs no note.
#[tokio::test]
async fn a_first_or_fresh_read_has_no_note_but_a_time_to_stage() {
    let now = Utc::now();
    for (seen_at, resumed) in [(None, true), (Some(now), false)] {
        let mut store = MockMemoryDao::new();
        store
            .expect_seen_at()
            .returning(move |_| Ok(seen(now, seen_at)));
        let read = preload_changes(&memories(store), &preloading_task(), resumed, &reader())
            .await
            .expect("read");
        assert!(read.note.is_none());
        assert_eq!(read.read_at, Some(now));
    }
}

#[tokio::test]
async fn a_failed_read_is_an_error_not_an_empty_note() {
    let now = Utc::now();
    let mut store = MockMemoryDao::new();
    store
        .expect_seen_at()
        .returning(move |_| Ok(seen(now, Some(now))));
    store
        .expect_preload()
        .returning(|_, _, _, _, _, _| Err(sqlx::Error::PoolTimedOut));
    assert!(
        preload_changes(&memories(store), &preloading_task(), true, &reader())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_task_preloading_nothing_reads_nothing() {
    let task = make_task_row("task-1", "user-1");
    let read = preload_changes(&memories(MockMemoryDao::new()), &task, true, &reader())
        .await
        .expect("read");
    assert!(read.note.is_none() && read.read_at.is_none());
}

/// No `expect_preload`: a pattern naming no scope reads the Loop's, so a
/// Task without a Loop reads nothing for it.
#[tokio::test]
async fn a_task_without_a_loop_preloads_nothing() {
    let mut task = preloading_task();
    task.loop_id = None;
    assert!(
        preload_index(&memories(MockMemoryDao::new()), &task, &reader())
            .await
            .is_none()
    );
}

#[tokio::test]
async fn a_shared_scope_pattern_reads_that_scope_and_the_newest_come_first() {
    let mut task = preloading_task();
    task.workspace_id = Some("ws-1".to_string());
    task.memory_preload = vec![
        "triage:*".to_string(),
        "@workspace:conventions:*".to_string(),
    ];
    let mut store = MockMemoryDao::new();
    store
        .expect_preload()
        .withf(|scopes, _, prefixes, _, _, _| {
            scopes[0].scope == MemoryScope::Loop && prefixes == ["triage:"]
        })
        .returning(|_, _, _, _, _, _| Ok(vec![row("triage:SP-1", "loop", false)]));
    store
        .expect_preload()
        .withf(|scopes, _, prefixes, _, _, _| {
            scopes
                == [ScopeRef {
                    scope: MemoryScope::Workspace,
                    id: "ws-1".to_string(),
                }]
                && prefixes == ["conventions:"]
        })
        .returning(|_, _, _, _, _, _| {
            let mut newer = row("conventions:naming", "workspace", false);
            newer.updated_at += chrono::Duration::days(1);
            Ok(vec![newer])
        });
    store
        .expect_record_listings()
        .withf(|task_id, ids| task_id == "task-1" && ids.len() == 2)
        .times(1)
        .returning(|_, _| Ok(()));

    let index = preload_index(&memories(store), &task, &reader())
        .await
        .unwrap_or_default();
    let workspace = index.find("conventions:naming (workspace");
    let own = index.find("triage:SP-1 (loop");
    assert!(workspace.is_some() && workspace < own, "{index}");
}
