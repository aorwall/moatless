use axum::http::StatusCode;

use super::*;
use crate::test_support::{StubResponse, start_github_api_stub};

#[tokio::test]
async fn annotations_are_read_from_the_check_run_endpoint() {
    let stub = start_github_api_stub(|_method, path, uri| {
        if path == "/repos/acme/widgets/check-runs/31/annotations" {
            StubResponse::json(
                StatusCode::OK,
                serde_json::json!([{
                    "path": "crates/core/src/lib.rs",
                    "start_line": 10,
                    "end_line": 12,
                    "annotation_level": "failure",
                    "message": "comment block is 7 lines",
                }]),
            )
        } else {
            StubResponse::not_found(uri)
        }
    })
    .await;
    let api = GithubPrApi::new(test_client(), "ghp_test", stub.base_url().to_string());

    let annotations = api
        .get_check_run_annotations("acme", "widgets", 31)
        .await
        .expect("the stub answers with a list");

    assert_eq!(annotations.len(), 1);
    assert_eq!(annotations[0].path, "crates/core/src/lib.rs");
    assert_eq!(annotations[0].start_line, Some(10));
    assert_eq!(annotations[0].end_line, Some(12));
    assert_eq!(annotations[0].annotation_level.as_deref(), Some("failure"));

    let recorded = stub.recorded_requests().await;
    assert_eq!(recorded.len(), 1);
    assert!(
        recorded[0].uri.contains("per_page=100"),
        "got {}",
        recorded[0].uri
    );
}

#[tokio::test]
async fn a_rejected_annotations_read_is_an_error_not_an_empty_list() {
    let stub = start_github_api_stub(|_method, _path, _uri| {
        StubResponse::json(
            StatusCode::FORBIDDEN,
            serde_json::json!({"message": "Resource not accessible"}),
        )
    })
    .await;
    let api = GithubPrApi::new(test_client(), "ghp_test", stub.base_url().to_string());

    let err = api
        .get_check_run_annotations("acme", "widgets", 31)
        .await
        .expect_err("403 must not read as zero annotations");
    assert!(
        matches!(
            err,
            AdapterError::Shared(SharedAdapterError::AccessDenied(_))
        ),
        "got {err:?}"
    );
}
