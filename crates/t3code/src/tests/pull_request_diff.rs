//! `POST /api/pull-requests/diff` refusals: each answers the 502 T3's
//! `PullRequestOperationError` declares, and names its cause in the log.

use super::fixtures::*;
use super::logs::CapturedLogs;
use super::*;
use crate::ports::PullRequestError;
use crate::pull_request_list::tests::ProjectRepositories;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

const RATE_LIMITED: &str =
    "GitHub's API rate limit for this account is spent; try again after 07:08 UTC.";

/// The response's status, its `detail`, and the WARN-and-above lines logged
/// while answering `body`. Asserts the 502 is marked for the trace layer's
/// WARN exactly when it was not already logged at ERROR.
async fn diff(state: UiRpcState, body: Value) -> (StatusCode, String, String) {
    let mut request = Request::post("/api/pull-requests/diff")
        .body(Body::from(body.to_string()))
        .unwrap();
    request.extensions_mut().insert(viewer());
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::WARN)
        .finish();
    let response = {
        let _guard = tracing::subscriber::set_default(subscriber);
        router(state).oneshot(request).await.unwrap()
    };
    let status = response.status();
    let marked = response
        .extensions()
        .get::<moatless_types::http::RelayedUpstreamFailure>()
        .is_some();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let error: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["operation"], "pullRequests.diff");
    let logged = logs.text();
    assert_eq!(marked, !logged.contains("ERROR"), "{logged}");
    (
        status,
        error["detail"].as_str().unwrap().to_string(),
        logged,
    )
}

#[tokio::test]
async fn an_incomplete_reference_is_logged_with_its_detail() {
    let (status, detail, logged) = diff(
        state(),
        json!({ "projectId": "ws-1", "repository": "acme/app" }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(logged.contains("WARN"), "{logged}");
    assert!(
        logged.contains(&detail),
        "the refusal reached no log: {logged}"
    );
}

/// The case a GitHub credential held back after its quota ran out: the host
/// answers without a request, so only the logged detail tells it apart.
#[tokio::test]
async fn a_host_refusal_is_logged_with_its_detail() {
    let mut state = state();
    state.pull_request_reviews = Arc::new(ProjectRepositories::new(|_| {
        Err(PullRequestError::Unavailable(RATE_LIMITED.to_string()))
    }));

    let (status, detail, logged) = diff(
        state,
        json!({ "projectId": "ws-1", "repository": "acme/app", "number": 7 }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(detail, RATE_LIMITED);
    assert!(logged.contains("WARN"), "{logged}");
    assert!(
        logged.contains(RATE_LIMITED),
        "the refusal reached no log: {logged}"
    );
    assert!(logged.contains(&viewer().user_id.to_string()), "{logged}");
}

/// A host failure is logged once, at ERROR with its cause, not again at WARN.
#[tokio::test]
async fn a_host_failure_is_logged_once() {
    let mut state = state();
    state.pull_request_reviews = Arc::new(ProjectRepositories::new(|_| {
        Err(PullRequestError::Failed("connection reset".to_string()))
    }));

    let (status, _, logged) = diff(
        state,
        json!({ "projectId": "ws-1", "repository": "acme/app", "number": 7 }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(logged.contains("connection reset"), "{logged}");
    assert!(!logged.contains("WARN"), "{logged}");
}
