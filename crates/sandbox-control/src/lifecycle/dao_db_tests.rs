//! [`PgLifecycleDao`] against an isolated, migrated Postgres.

use super::super::test_support::{seed_bare_task, seed_task as seed};
use super::*;
use moatless_types::sandbox::SandboxStatus;
use sqlx::PgPool;

fn marker(kind: OperationKind, generation: i64) -> CorrelationMarker {
    CorrelationMarker::new(kind, OperationGeneration(generation), Utc::now())
}

#[sqlx::test]
async fn allocate_generation_is_monotonic(pool: PgPool) {
    seed(&pool, "t1").await;
    let store = PgLifecycleDao::new(pool);
    assert_eq!(
        store
            .allocate_generation(&SandboxId::new("t1"))
            .await
            .unwrap(),
        OperationGeneration(1)
    );
    assert_eq!(
        store
            .allocate_generation(&SandboxId::new("t1"))
            .await
            .unwrap(),
        OperationGeneration(2)
    );
    assert_eq!(
        store
            .allocate_generation(&SandboxId::new("t1"))
            .await
            .unwrap(),
        OperationGeneration(3)
    );
}

#[sqlx::test]
async fn persist_intent_change_then_unchanged_and_load_round_trips(pool: PgPool) {
    seed(&pool, "t1").await;
    let store = PgLifecycleDao::new(pool);
    let write = IntentWrite {
        desired_state: SandboxDesiredState::Stopped,
        stop_reason: Some(SandboxStopReason::User),
        retention: None,
        marker: marker(OperationKind::Stop, 1),
    };
    assert_eq!(
        store
            .persist_intent(&SandboxId::new("t1"), &write)
            .await
            .unwrap(),
        IntentEffect::Changed
    );
    // Same intent, fresh marker → the intent axis is Unchanged even though the
    // marker moved (Changed covers only desired-state / reason / retention).
    let write2 = IntentWrite {
        marker: marker(OperationKind::Stop, 2),
        ..write.clone()
    };
    assert_eq!(
        store
            .persist_intent(&SandboxId::new("t1"), &write2)
            .await
            .unwrap(),
        IntentEffect::Unchanged
    );

    let loaded = store
        .load(&TaskId::new("t1"))
        .await
        .unwrap()
        .expect("intent");
    assert_eq!(loaded.desired_state, SandboxDesiredState::Stopped);
    assert_eq!(loaded.stop_reason, Some(SandboxStopReason::User));
    let m = loaded.marker.expect("marker");
    assert_eq!(m.kind, OperationKind::Stop);
    assert_eq!(m.generation, OperationGeneration(2));
}

#[sqlx::test]
async fn remove_persists_retention_and_fact_commit_clears_marker(pool: PgPool) {
    seed(&pool, "t1").await;
    let store = PgLifecycleDao::new(pool.clone());
    store
        .persist_intent(
            &SandboxId::new("t1"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Removed,
                stop_reason: Some(SandboxStopReason::Cleanup),
                retention: Some(ArchiveRetention::RetainArchives),
                marker: marker(OperationKind::Remove, 5),
            },
        )
        .await
        .unwrap();

    let event = LifecycleEvent {
        event_id: "sandbox:t1:5:removed".to_string(),
        generation: OperationGeneration(5),
        fact: EventFact::Removed,
        status: SandboxStatus::Removed,
        stop_reason: None,
        failure: None,
    };
    store
        .commit_fact_and_clear_marker(&SandboxId::new("t1"), &TaskId::new("t1"), &event)
        .await
        .unwrap();
    // At-least-once retry of the same generation must not duplicate the row.
    store
        .commit_fact_and_clear_marker(&SandboxId::new("t1"), &TaskId::new("t1"), &event)
        .await
        .unwrap();

    let after = store.load(&TaskId::new("t1")).await.unwrap().unwrap();
    assert!(after.marker.is_none(), "completion clears the marker");
    // Desired state + retention survive the marker clear.
    assert_eq!(after.desired_state, SandboxDesiredState::Removed);
    assert_eq!(after.retention, Some(ArchiveRetention::RetainArchives));

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM task_events WHERE event_id = $1")
        .bind("sandbox:t1:5:removed")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "deterministic id persists exactly once");
}

#[sqlx::test]
async fn clear_marker_only_clears_the_matching_generation(pool: PgPool) {
    seed(&pool, "t1").await;
    let store = PgLifecycleDao::new(pool);
    store
        .persist_intent(
            &SandboxId::new("t1"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Running,
                stop_reason: None,
                retention: None,
                marker: marker(OperationKind::Start, 1),
            },
        )
        .await
        .unwrap();
    assert!(
        store
            .load(&TaskId::new("t1"))
            .await
            .unwrap()
            .unwrap()
            .marker
            .is_some()
    );
    store
        .clear_marker(&SandboxId::new("t1"), OperationGeneration(2))
        .await
        .unwrap();
    assert!(
        store
            .load(&TaskId::new("t1"))
            .await
            .unwrap()
            .unwrap()
            .marker
            .is_some(),
        "late acknowledgement must not clear a newer marker"
    );
    store
        .clear_marker(&SandboxId::new("t1"), OperationGeneration(1))
        .await
        .unwrap();
    let after = store.load(&TaskId::new("t1")).await.unwrap().unwrap();
    assert!(after.marker.is_none());
    // Desired state is untouched by a marker clear.
    assert_eq!(after.desired_state, SandboxDesiredState::Running);
}

#[sqlx::test]
async fn late_fact_commit_does_not_clear_a_newer_generation(pool: PgPool) {
    seed(&pool, "t1").await;
    let store = PgLifecycleDao::new(pool);
    store
        .persist_intent(
            &SandboxId::new("t1"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Running,
                stop_reason: None,
                retention: None,
                marker: marker(OperationKind::Restart, 2),
            },
        )
        .await
        .unwrap();

    let old_event = LifecycleEvent {
        event_id: "sandbox:t1:1:error".to_string(),
        generation: OperationGeneration(1),
        fact: EventFact::Error,
        status: SandboxStatus::Error,
        stop_reason: None,
        failure: None,
    };
    store
        .commit_fact_and_clear_marker(&SandboxId::new("t1"), &TaskId::new("t1"), &old_event)
        .await
        .unwrap();

    let after = store.load(&TaskId::new("t1")).await.unwrap().unwrap();
    assert_eq!(
        after.marker.map(|marker| marker.generation),
        Some(OperationGeneration(2))
    );
}

#[sqlx::test]
async fn reconcile_candidates_covers_desired_running_participants_and_incomplete_markers(
    pool: PgPool,
) {
    use super::super::test_support::seed_task_with;
    // Desired Running + Open → candidate.
    seed_task_with(&pool, "run-open", "open", "running").await;
    // Desired Running + Error → candidate (Error participates).
    seed_task_with(&pool, "run-error", "error", "running").await;
    // Desired Running + Closed → not a candidate (does not participate).
    seed_task_with(&pool, "run-closed", "closed", "running").await;
    // Desired Stopped + Open → not a candidate on the desired-Running branch…
    seed_task_with(&pool, "stopped-open", "open", "stopped").await;
    // …until it carries an incomplete operation marker (a crashed stop/remove).
    let store = PgLifecycleDao::new(pool.clone());
    store
        .persist_intent(
            &SandboxId::new("stopped-open"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Stopped,
                stop_reason: Some(SandboxStopReason::User),
                retention: None,
                marker: marker(OperationKind::Stop, 1),
            },
        )
        .await
        .unwrap();

    let mut got: Vec<String> = store
        .reconcile_candidates()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.task_id)
        .collect();
    got.sort();
    assert_eq!(got, vec!["run-error", "run-open", "stopped-open"]);
}

#[sqlx::test]
async fn toward_running_persist_stamps_started_at_and_non_running_preserves_it(pool: PgPool) {
    seed(&pool, "t1").await;
    let store = PgLifecycleDao::new(pool.clone());
    let started_at = |pool: PgPool| async move {
        sqlx::query_scalar::<_, Option<chrono::DateTime<Utc>>>(
            "SELECT started_at FROM sandboxes WHERE sandbox_id = 't1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert!(
        started_at(pool.clone()).await.is_none(),
        "seed leaves it unset"
    );

    store
        .persist_intent(
            &SandboxId::new("t1"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Running,
                stop_reason: None,
                retention: None,
                marker: marker(OperationKind::Start, 1),
            },
        )
        .await
        .unwrap();
    let stamped = started_at(pool.clone())
        .await
        .expect("toward-running stamps started_at");

    // A later stop keeps the original start timestamp — only toward-running writes it.
    store
        .persist_intent(
            &SandboxId::new("t1"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Stopped,
                stop_reason: Some(SandboxStopReason::User),
                retention: None,
                marker: marker(OperationKind::Stop, 2),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        started_at(pool).await,
        Some(stamped),
        "non-running persist preserves started_at"
    );
}

// ---- Persistence matrix ----

async fn sandbox_row_count(pool: &PgPool, task_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM sandboxes WHERE sandbox_id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn lifecycle_writes_intent_onto_the_row_task_creation_made(pool: PgPool) {
    // Task creation writes the row; the first lifecycle operation states
    // intent on it rather than creating a second one.
    seed_bare_task(&pool, "t1", "open").await;
    assert_eq!(
        sandbox_row_count(&pool, "t1").await,
        1,
        "task creation wrote the row"
    );

    let store = PgLifecycleDao::new(pool.clone());
    let effect = store
        .persist_intent(
            &SandboxId::new("t1"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Running,
                stop_reason: None,
                retention: None,
                marker: marker(OperationKind::Start, 1),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        effect,
        IntentEffect::Changed,
        "stopped -> running is a change"
    );
    assert_eq!(sandbox_row_count(&pool, "t1").await, 1, "still one row");
}

#[sqlx::test]
async fn a_sandbox_with_no_row_refuses_allocation_and_intent(pool: PgPool) {
    // No row means no Sandbox. Lifecycle names it rather than creating one
    // whose shape it would have to guess.
    seed_bare_task(&pool, "t1", "open").await;
    sqlx::query("UPDATE tasks SET sandbox_id = NULL WHERE task_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM sandboxes WHERE sandbox_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    let store = PgLifecycleDao::new(pool.clone());

    let allocate = store
        .allocate_generation(&SandboxId::new("t1"))
        .await
        .unwrap_err();
    assert!(
        allocate.context.contains("t1"),
        "error names the sandbox: {allocate}"
    );

    let persist = store
        .persist_intent(
            &SandboxId::new("t1"),
            &IntentWrite {
                desired_state: SandboxDesiredState::Running,
                stop_reason: None,
                retention: None,
                marker: marker(OperationKind::Start, 1),
            },
        )
        .await
        .unwrap_err();
    assert!(
        persist.context.contains("t1"),
        "error names the sandbox: {persist}"
    );
}

#[sqlx::test]
async fn load_reads_the_owner_off_the_sandbox_and_visibility_off_the_task(pool: PgPool) {
    // One read answers who may reach the Sandbox. The owner is the Sandbox's
    // own; `visibility` is the Task's, because a public Task grants read.
    seed_bare_task(&pool, "t1", "open").await;
    sqlx::query("UPDATE sandboxes SET owner_user_id = NULL WHERE sandbox_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tasks SET visibility = 'public' WHERE task_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    let store = PgLifecycleDao::new(pool.clone());

    let intent = store
        .load(&TaskId::new("t1"))
        .await
        .unwrap()
        .expect("task exists");
    assert_eq!(intent.owner_user_id, None);
    assert_eq!(intent.visibility, moatless_types::task::Visibility::Public);

    // With the Sandbox row gone it is still ownerless, which reaches nobody
    // but an admin.
    sqlx::query("DELETE FROM sandboxes WHERE sandbox_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    let intent = store
        .load(&TaskId::new("t1"))
        .await
        .unwrap()
        .expect("task exists");
    assert_eq!(intent.owner_user_id, None);
}

#[sqlx::test]
async fn a_never_operated_sandbox_is_converged_stopped_and_no_candidate(pool: PgPool) {
    // The row task creation writes reads as never-requested: converged
    // Stopped at the intent epoch (so any Message supersedes it), and the
    // Task is not a reconciler candidate.
    seed_bare_task(&pool, "t1", "open").await;
    let store = PgLifecycleDao::new(pool.clone());

    let intent = store
        .load(&TaskId::new("t1"))
        .await
        .unwrap()
        .expect("task exists");
    assert_eq!(intent.desired_state, SandboxDesiredState::Stopped);
    assert!(intent.marker.is_none());
    assert_eq!(intent.stop_reason, None);
    assert_eq!(
        intent.desired_state_updated_at,
        sandbox_intent_epoch(),
        "no intent timestamp"
    );

    assert!(
        store.reconcile_candidates().await.unwrap().is_empty(),
        "a never-operated Sandbox is converged, not a candidate",
    );
}

#[sqlx::test]
async fn generation_allocation_leaves_intent_at_epoch(pool: PgPool) {
    seed_bare_task(&pool, "t1", "open").await;
    let store = PgLifecycleDao::new(pool.clone());

    assert_eq!(
        store
            .allocate_generation(&SandboxId::new("t1"))
            .await
            .unwrap(),
        OperationGeneration(1)
    );

    let intent = store
        .load(&TaskId::new("t1"))
        .await
        .unwrap()
        .expect("task exists");
    assert_eq!(intent.desired_state, SandboxDesiredState::Stopped);
    assert_eq!(intent.desired_state_updated_at, sandbox_intent_epoch());
}

#[sqlx::test]
async fn sandbox_row_survives_task_deletion(pool: PgPool) {
    seed(&pool, "t1").await;
    assert_eq!(sandbox_row_count(&pool, "t1").await, 1);
    sqlx::query("DELETE FROM tasks WHERE task_id = 't1'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        sandbox_row_count(&pool, "t1").await,
        1,
        "a Sandbox row is independent of any one member Task",
    );
}

/// A sidebar shows whether a session is running, so intent moving is a
/// listing change and intent *not* moving is not.
///
/// Recording on the call rather than the effect would advance the
/// deployment's position counter for bookkeeping churn no sidebar shows.
#[sqlx::test]
async fn intent_records_a_listing_change_only_when_it_actually_moves(pool: PgPool) {
    seed(&pool, "t1").await;
    let store = PgLifecycleDao::new(pool.clone());
    // `seed` leaves the Sandbox running, so stopping it is the move.
    let write = IntentWrite {
        desired_state: SandboxDesiredState::Stopped,
        stop_reason: Some(SandboxStopReason::User),
        retention: None,
        marker: marker(OperationKind::Stop, 1),
    };
    assert_eq!(
        store
            .persist_intent(&SandboxId::new("t1"), &write)
            .await
            .unwrap(),
        IntentEffect::Changed
    );

    let changes = moatless_core::change_feed::listing::changes_after(&pool, 0, 10)
        .await
        .unwrap();
    assert_eq!(
        changes.len(),
        1,
        "the session moved and nothing recorded it"
    );
    assert_eq!(changes[0].task_id(), Some("t1"));
    let after_move = moatless_core::change_feed::listing::current_position(&pool)
        .await
        .unwrap();

    // Same intent, a fresh marker: the correlation churn every operation
    // writes, and nothing a sidebar carries.
    let again = IntentWrite {
        marker: marker(OperationKind::Stop, 2),
        ..write.clone()
    };
    assert_eq!(
        store
            .persist_intent(&SandboxId::new("t1"), &again)
            .await
            .unwrap(),
        IntentEffect::Unchanged
    );
    assert_eq!(
        moatless_core::change_feed::listing::current_position(&pool)
            .await
            .unwrap(),
        after_move,
        "rewriting the marker advanced the deployment's position counter"
    );
}

/// `record_change`'s "call this last" rule, for the one mutation site an
/// integration test cannot reach since `PgLifecycleDao` is `pub(crate)`.
///
/// Holds the `sandboxes` row `FOR UPDATE`, then takes the counter on a
/// third connection; reversing that order would deadlock with every
/// conversation mutation.
#[sqlx::test]
async fn an_intent_write_blocked_on_the_sandbox_row_is_not_holding_the_counter(pool: PgPool) {
    use moatless_core::change_feed::listing::test_support::{
        Probe, probe_counter, waits_for_a_lock,
    };

    seed(&pool, "t1").await;

    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT sandbox_id FROM sandboxes WHERE sandbox_id = 't1' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();

    let store = PgLifecycleDao::new(pool.clone());
    let write = tokio::spawn(async move {
        store
            .persist_intent(
                &SandboxId::new("t1"),
                &IntentWrite {
                    desired_state: SandboxDesiredState::Stopped,
                    stop_reason: Some(SandboxStopReason::User),
                    retention: None,
                    marker: marker(OperationKind::Stop, 1),
                },
            )
            .await
            .unwrap()
    });
    assert!(
        waits_for_a_lock(&pool, &write).await.unwrap(),
        "the intent write did not wait for the `sandboxes` row, so this \
         proves nothing about the order it takes its locks in"
    );

    assert!(
        matches!(
            probe_counter(&pool, "t2").await.unwrap(),
            Probe::Recorded(_)
        ),
        "the intent write was holding the deployment's counter while it \
         waited for the `sandboxes` row"
    );

    holder.rollback().await.unwrap();
    assert_eq!(write.await.unwrap(), IntentEffect::Changed);
}
