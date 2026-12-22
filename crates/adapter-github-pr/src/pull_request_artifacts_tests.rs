use axum::http::{Method, StatusCode};

use super::*;
use crate::api::http_client;
use crate::test_support::{GithubApiStub, StubResponse, start_github_api_stub};

fn row(number: u64, kind: &str, body: &str) -> serde_json::Value {
    serde_json::json!({
        "number": number,
        "name": format!("report {number}"),
        "type": kind,
        "body": body,
        "commit_oid": "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567",
        "updated_at": "2026-12-18T09:00:00Z",
        "updated_by_actor": { "login": "octocat" },
    })
}

/// A stub answering every artifacts read with `rows`, and with `link` as its
/// `Link` header.
async fn artifacts_stub(rows: serde_json::Value, link: &'static str) -> GithubApiStub {
    start_github_api_stub(move |method, path, uri| {
        if method == Method::GET && path == "/repos/acme/widgets/pulls/7/artifacts" {
            StubResponse::linked(link, rows.clone())
        } else {
            StubResponse::not_found(uri)
        }
    })
    .await
}

fn api(stub: &GithubApiStub) -> GithubPrApi {
    GithubPrApi::new(
        http_client(moatless_core::config::HttpConfig::default().github),
        "ghp_viewer",
        stub.base_url().to_string(),
    )
}

#[tokio::test]
async fn a_page_is_read_as_the_viewer_and_says_whether_another_follows() {
    let stub = artifacts_stub(
        serde_json::json!([
            row(1, "generic", "# Coverage"),
            row(2, "embedded_html", "<h1>Trace</h1>"),
        ]),
        r#"<https://api.github.com/x?page=1>; rel="prev", <https://api.github.com/x?page=3>; rel="next""#,
    )
    .await;
    let page = pull_request_artifacts(&api(&stub), "acme", "widgets", 7, 2, Some("0a1b2c3"))
        .await
        .unwrap();

    assert!(page.has_next_page);
    assert_eq!(page.items[0].markdown.as_deref(), Some("# Coverage"));
    assert_eq!(page.items[0].html, None);
    assert_eq!(page.items[0].author.as_deref(), Some("octocat"));
    assert_eq!(page.items[1].markdown, None);
    assert_eq!(page.items[1].html.as_deref(), Some("<h1>Trace</h1>"));

    let requests = stub.recorded_requests().await;
    assert_eq!(
        requests[0].uri,
        "/repos/acme/widgets/pulls/7/artifacts?per_page=5&page=2&commit_oid=0a1b2c3"
    );
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer ghp_viewer")
    );
}

/// `[]` with no `Link` is what GitHub answered for soaplabs/moatless#2086.
#[tokio::test]
async fn a_pull_request_without_artifacts_is_an_empty_last_page() {
    let stub = artifacts_stub(serde_json::json!([]), "").await;
    let page = pull_request_artifacts(&api(&stub), "acme", "widgets", 7, 1, None)
        .await
        .unwrap();
    assert_eq!(page, PullRequestArtifactPage::default());
    assert_eq!(
        stub.recorded_requests().await[0].uri,
        "/repos/acme/widgets/pulls/7/artifacts?per_page=5&page=1"
    );
}

#[tokio::test]
async fn an_artifact_too_large_or_of_another_kind_is_listed_without_its_body() {
    let mut anonymous = row(3, "archive", "PK");
    anonymous["updated_by_actor"] = serde_json::Value::Null;
    anonymous["commit_oid"] = serde_json::Value::Null;
    let stub = artifacts_stub(
        serde_json::json!([
            row(1, "generic", &"é".repeat(MAX_MARKDOWN_CHARS)),
            row(2, "generic", &"a".repeat(MAX_MARKDOWN_CHARS + 1)),
            anonymous,
            row(4, "embedded_html", &"a".repeat(MAX_HTML_BYTES + 1)),
        ]),
        "",
    )
    .await;
    let page = pull_request_artifacts(&api(&stub), "acme", "widgets", 7, 1, None)
        .await
        .unwrap();
    let shown: Vec<bool> = page
        .items
        .iter()
        .map(|item| item.markdown.is_some() || item.html.is_some())
        .collect();
    assert_eq!(shown, [true, false, false, false]);
    assert_eq!(page.items[2].author, None);
    assert_eq!(page.items[2].commit_sha, None);
}

/// What GitHub answers a token without `pull_requests: read` on the
/// repository.
#[tokio::test]
async fn a_token_that_may_not_read_pull_requests_is_refused() {
    let stub = start_github_api_stub(|_, _, _| {
        StubResponse::json(
            StatusCode::FORBIDDEN,
            serde_json::json!({"message": "Resource not accessible by integration", "status": "403"}),
        )
    })
    .await;
    let result = pull_request_artifacts(&api(&stub), "acme", "widgets", 7, 1, None).await;
    assert!(result.is_err());
}
