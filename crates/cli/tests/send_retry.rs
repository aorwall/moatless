//! `moat send --task` against a stub backend that loses its answers: one run
//! retries under one key, and two runs never share one.

#![expect(clippy::expect_used, reason = "tests fail by panicking")]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

/// Every `idempotencyKey` the stub was sent, in order.
type Keys = Arc<Mutex<Vec<String>>>;

/// Takes every message but answers a key's first request with a 502, as a proxy
/// does when the backend restarts behind it.
async fn stub_backend(keys: Keys) -> String {
    let app = Router::new().route(
        "/api/v1/tasks/{id}/messages",
        post(move |axum::Json(body): axum::Json<Value>| {
            let keys = Arc::clone(&keys);
            async move { answer(&keys, &body) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    format!("http://{addr}")
}

fn answer(keys: &Keys, body: &Value) -> Response {
    let key = body["idempotencyKey"]
        .as_str()
        .expect("a send carries a key")
        .to_string();
    let mut keys = keys.lock().expect("lock");
    let retried = keys.contains(&key);
    keys.push(key);
    if !retried {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    axum::Json(json!({ "status": "alreadySent", "timestamp": "2026-12-01T00:00:00Z" }))
        .into_response()
}

async fn send_continue(base_url: &str) -> String {
    let home = tempfile::tempdir().expect("temp home");
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_moat"))
        .args(["send", "--task", "t-1", "--text", "continue"])
        .env_clear()
        .env("HOME", home.path())
        .env("MOATLESS_API_URL", base_url)
        .env("MOATLESS_API_KEY", "mvk_test")
        .output()
        .await
        .expect("runs moat");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8")
}

#[tokio::test]
async fn a_run_retries_under_its_own_key() {
    let keys = Keys::default();
    let base_url = stub_backend(Arc::clone(&keys)).await;

    let printed = send_continue(&base_url).await;
    send_continue(&base_url).await;

    assert!(printed.contains("by an earlier attempt"), "{printed}");
    let keys = keys.lock().expect("lock");
    let [first, first_retry, second, second_retry] = keys.as_slice() else {
        panic!("each run posts twice: {keys:?}");
    };
    assert_eq!(first, first_retry);
    assert_eq!(second, second_retry);
    assert_ne!(first, second);
}
