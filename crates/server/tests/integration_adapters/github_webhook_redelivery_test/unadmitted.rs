//! A webhook that failed before anything was admitted.

use axum::http::StatusCode;
use sqlx::PgPool;

use super::{deliver, issue_comment_payload, replica, seed_fixtures};

/// GitHub never resends on its own, so its hook log is where a delivery that
/// failed before admission has to show as failed.
#[sqlx::test]
async fn a_webhook_that_failed_on_a_read_is_not_acknowledged(pool: PgPool) {
    seed_fixtures(&pool, "task-unread").await;
    let state = replica(&pool);
    pool.close().await;

    let status = deliver(
        &state,
        "issue_comment",
        "delivery-unread",
        &issue_comment_payload(9101, "octocat"),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}
