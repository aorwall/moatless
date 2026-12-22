//! The merge queue entry a webhook clears, as `pullRequests.summary` reads it.

use moatless_backend::t3code::backend::AppStateBoundPullRequests;
use moatless_t3code::ports::{BoundPullRequest, BoundPullRequestSource};
use moatless_types::pull_request_conversation::MergeQueueState;

use super::*;

async fn bound(state: &AppState, task_id: &str) -> BoundPullRequest {
    AppStateBoundPullRequests(state.clone())
        .bound_pull_requests(task_id)
        .await
        .pop()
        .expect("the Task is bound to one pull request")
}

/// The summary reads the row the webhook wrote, not a status this process
/// fetched before it: nothing here is read from GitHub.
#[sqlx::test]
async fn merging_out_of_the_queue_reaches_the_summary_without_a_fetch(pool: PgPool) {
    let (base_url, requests) = request_counting_github_stub().await;
    seed_fixtures(&pool, "task-merge-queue").await;
    sqlx::query(
        r#"UPDATE task_bindings
              SET external_status = 'open', external_state_kind = 'open',
                  external_status_updated_at = now(),
                  external_status_raw = '{"title": "Add widgets", "baseRef": "main",
                      "headRef": "feature", "checksState": "passing",
                      "mergeQueue": {"state": "awaiting-checks", "position": 2}}'
            WHERE id = 'binding-1'"#,
    )
    .execute(&pool)
    .await
    .expect("seed the live read's blob");
    let state = stubbed_replica(&pool, &base_url);

    let queued = bound(&state, "task-merge-queue").await;
    let entry = queued.merge_queue.expect("queued");
    assert_eq!(entry.state, MergeQueueState::AwaitingChecks);
    assert_eq!(entry.position, 2);

    let status = deliver(
        &state,
        "pull_request",
        "delivery-merged",
        &pull_request_payload("closed", "closed", true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, raw, _) = wait_for(&pool, |state| {
        state
            .2
            .as_ref()
            .is_some_and(|raw| raw.get("mergeQueue") == Some(&serde_json::Value::Null))
    })
    .await;
    assert_eq!(raw.expect("blob")["checksState"], "passing");

    let left = bound(&state, "task-merge-queue").await;
    assert_eq!(left.merge_queue, None);
    assert!(left.status_read_at > queued.status_read_at);
    assert!(requests.lock().await.is_empty());
}

/// A row past its time that cannot be read again still names its pull request.
#[sqlx::test]
async fn a_stale_row_stands_when_its_host_cannot_be_read(pool: PgPool) {
    let (base_url, _requests) = request_counting_github_stub().await;
    seed_fixtures(&pool, "task-stale-row").await;
    sqlx::query(
        r#"UPDATE task_bindings
              SET external_status = 'open', external_state_kind = 'open',
                  external_status_updated_at = now() - interval '1 hour',
                  external_status_raw = '{"title": "Add widgets", "baseRef": "main",
                      "headRef": "feature"}'
            WHERE id = 'binding-1'"#,
    )
    .execute(&pool)
    .await
    .expect("seed a stale blob");
    let state = stubbed_replica(&pool, &base_url);
    assert_eq!(bound(&state, "task-stale-row").await.title, "Add widgets");
}
