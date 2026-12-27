//! An operation that waited for the lock acts on what the previous holder left,
//! never on what the Task looked like before the wait.

use super::super::*;
use super::harness::*;

fn log(h: &Harness) -> Vec<String> {
    h.log.lock().expect("lock").clone()
}

#[tokio::test]
async fn a_task_closed_during_the_wait_is_not_brought_up() {
    for kind in [
        OperationKind::Start,
        OperationKind::Restart,
        OperationKind::Redeploy,
    ] {
        // One each: the first wait leaves the store closed for the next.
        let h = harness_changed_under_lock(open_stopped(), closed_removed());
        let result = match kind {
            OperationKind::Start => h.lifecycle.start("t").await,
            OperationKind::Restart => h.lifecycle.restart("t").await,
            _ => h.lifecycle.redeploy("t").await,
        };
        assert!(
            matches!(result, Err(LifecycleError::NotAllowed { .. })),
            "{kind:?}: {result:?}"
        );
        assert!(log(&h).is_empty(), "{kind:?}");
        assert_eq!(
            h.store.current().expect("intent").desired_state,
            SandboxDesiredState::Removed
        );
    }
}

#[tokio::test]
async fn a_stop_leaves_a_removal_made_during_the_wait() {
    let h = harness_changed_under_lock(open_running(), closed_removed());
    let out = h
        .lifecycle
        .stop("t", SandboxStopReason::IdleReaper)
        .await
        .expect("no-op");

    assert!(out.is_pure_no_op());
    assert!(log(&h).is_empty());
    let current = h.store.current().expect("intent");
    assert_eq!(current.desired_state, SandboxDesiredState::Removed);
    assert_eq!(current.retention, Some(ArchiveRetention::RetainArchives));
}

#[tokio::test]
async fn a_remove_resumes_the_unfinished_remove_it_waited_for() {
    let marker = CorrelationMarker::new(OperationKind::Remove, OperationGeneration(5), fixed_now());
    let unfinished = TaskIntent {
        marker: Some(marker),
        ..closed_removed()
    };
    let h = harness_changed_under_lock(open_running(), unfinished);
    h.lifecycle
        .remove("t", ArchiveRetention::DeleteArchives)
        .await
        .expect("removes");

    let ctx = h.runtime.last_ctx.lock().expect("lock").expect("ran");
    assert_eq!(ctx.operation_generation, OperationGeneration(5));
    assert_eq!(
        h.store.current().expect("intent").retention,
        Some(ArchiveRetention::RetainArchives)
    );
}

#[tokio::test]
async fn a_sandbox_started_during_the_wait_keeps_its_volume() {
    let h = harness_changed_under_lock(open_stopped(), open_running());
    let archive = RecordingArchive::heading(
        h.log.clone(),
        Ok(Some(fixed_now() + chrono::Duration::seconds(60))),
    );
    let out = h
        .lifecycle
        .clone()
        .with_workspace_archive(archive)
        .archive_storage("t")
        .await
        .expect("skips");

    assert!(out.is_pure_no_op());
    assert!(log(&h).is_empty());
    assert!(!h.store.storage_reclaimed());
}

#[tokio::test]
async fn a_task_deleted_during_the_wait_is_not_found() {
    let h = harness_changed_under_lock(open_running(), None);
    let result = h.lifecycle.start("t").await;

    assert!(matches!(result, Err(LifecycleError::TaskNotFound(_))));
    assert!(log(&h).is_empty());
}
