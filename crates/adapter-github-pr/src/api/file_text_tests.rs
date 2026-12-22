use axum::Router;
use axum::extract::RawQuery;
use axum::http::Uri;
use axum::routing::get;

use super::*;

async fn serve() -> GithubPrApi {
    async fn contents(uri: Uri, RawQuery(query): RawQuery) -> Vec<u8> {
        match (uri.path(), query.as_deref()) {
            ("/repos/acme/app/contents/docs/a%20b.md", Some("ref=abc123")) => b"hello".to_vec(),
            ("/repos/acme/app/contents/logo.png", _) => vec![0x89, 0, 1],
            ("/repos/acme/app/contents/big.txt", _) => vec![b'a'; MAX_FILE_BYTES + 1],
            _ => b"unexpected".to_vec(),
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    async fn compare(uri: Uri) -> axum::Json<serde_json::Value> {
        assert_eq!(uri.path(), "/repos/acme/app/compare/main1...head1");
        axum::Json(serde_json::json!({ "merge_base_commit": { "sha": "fork1" } }))
    }
    let app = Router::new()
        .route("/repos/acme/app/contents/{*path}", get(contents))
        .route("/repos/acme/app/compare/{range}", get(compare));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    GithubPrApi::new(test_client(), "ghp_test", format!("http://{address}"))
}

#[tokio::test]
async fn a_file_is_read_at_its_revision_with_its_path_escaped() {
    let api = serve().await;
    let text = api
        .file_text("acme", "app", "docs/a b.md", "abc123")
        .await
        .unwrap();
    assert_eq!(text, "hello");
}

#[tokio::test]
async fn a_binary_file_is_refused() {
    let api = serve().await;
    let error = api
        .file_text("acme", "app", "logo.png", "abc123")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("binary"), "{error}");
}

#[tokio::test]
async fn the_merge_base_is_read_from_the_comparison() {
    let api = serve().await;
    let base = api
        .merge_base("acme", "app", "main1", "head1")
        .await
        .unwrap();
    assert_eq!(base, "fork1");
}

#[tokio::test]
async fn a_file_over_the_cap_is_refused() {
    let api = serve().await;
    let error = api
        .file_text("acme", "app", "big.txt", "abc123")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("too large"), "{error}");
}
