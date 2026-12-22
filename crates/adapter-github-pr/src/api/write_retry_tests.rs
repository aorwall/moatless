use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{Method, StatusCode};

use super::*;
use crate::test_support::{StubResponse, start_github_api_stub};

fn posts(requests: &[crate::test_support::RecordedGithubRequest]) -> usize {
    requests.iter().filter(|r| r.method == "POST").count()
}

#[tokio::test]
async fn a_create_github_fails_once_is_resent() {
    let sent = Arc::new(AtomicUsize::new(0));
    let stub = start_github_api_stub({
        let sent = sent.clone();
        move |_, _, _| {
            if sent.fetch_add(1, Ordering::SeqCst) == 0 {
                StubResponse::empty(StatusCode::INTERNAL_SERVER_ERROR)
            } else {
                StubResponse::json(StatusCode::CREATED, serde_json::json!({ "number": 9 }))
            }
        }
    })
    .await;
    let api = GithubPrApi::new(test_client(), "ghu_driver", stub.base_url());

    let pr = api
        .create_pr("acme", "repo", "t", "b", "head", "main", false)
        .await
        .expect("the resend opens it");

    assert_eq!(pr["number"], 9);
    assert_eq!(posts(&stub.recorded_requests().await), 2);
}

#[tokio::test]
async fn a_create_github_keeps_failing_names_the_empty_body() {
    let stub =
        start_github_api_stub(|_, _, _| StubResponse::empty(StatusCode::INTERNAL_SERVER_ERROR))
            .await;
    let api = GithubPrApi::new(test_client(), "ghu_driver", stub.base_url());

    let error = api
        .create_pr("acme", "repo", "t", "b", "head", "main", false)
        .await
        .expect_err("two 5xx fail the create");

    assert!(error.to_string().contains("(empty body)"), "{error}");
    assert_eq!(
        posts(&stub.recorded_requests().await),
        WRITE_ATTEMPTS as usize
    );
}

/// The 5xx posted the comment anyway, so resending it would post it twice.
#[tokio::test]
async fn a_comment_a_failed_post_made_is_found_rather_than_resent() {
    let stub = start_github_api_stub(|method, _, _| {
        if method == Method::POST {
            StubResponse::empty(StatusCode::BAD_GATEWAY)
        } else {
            StubResponse::json(
                StatusCode::OK,
                serde_json::json!([
                    { "id": 1, "body": "someone else" },
                    { "id": 2, "body": "hi" },
                ]),
            )
        }
    })
    .await;
    let api = GithubPrApi::new(test_client(), "ghu_driver", stub.base_url());

    let id = api
        .post_comment("acme", "repo", 7, "hi")
        .await
        .expect("the comment GitHub made is found");

    assert_eq!(id, 2);
    let requests = stub.recorded_requests().await;
    assert_eq!(posts(&requests), 1);
    assert!(
        requests.iter().any(|r| r.uri.contains("since=")),
        "{requests:?}"
    );
}

#[tokio::test]
async fn a_comment_a_failed_post_did_not_make_is_resent() {
    let sent = Arc::new(AtomicUsize::new(0));
    let stub = start_github_api_stub({
        let sent = sent.clone();
        move |method, _, _| {
            if method != Method::POST {
                StubResponse::json(StatusCode::OK, serde_json::json!([]))
            } else if sent.fetch_add(1, Ordering::SeqCst) == 0 {
                StubResponse::empty(StatusCode::INTERNAL_SERVER_ERROR)
            } else {
                StubResponse::json(StatusCode::CREATED, serde_json::json!({ "id": 5 }))
            }
        }
    })
    .await;
    let api = GithubPrApi::new(test_client(), "ghu_driver", stub.base_url());

    let id = api
        .post_comment("acme", "repo", 7, "hi")
        .await
        .expect("the resend posts it");

    assert_eq!(id, 5);
    assert_eq!(posts(&stub.recorded_requests().await), 2);
}
