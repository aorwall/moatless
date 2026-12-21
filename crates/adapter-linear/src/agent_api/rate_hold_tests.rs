//! A credential Linear refused for its budget is not asked again until the
//! reset Linear named.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::any;

use super::error_source_tests::RATE_LIMITED;
use super::*;
use moatless_adapter_model::test_support::stub_provider;

/// Captured from `issues.detail` on 19 Dec 2026, less its message text.
const COMPLEXITY_SPENT: &str = r#"{"errors":[{"message":"Rate limit exceeded. Only 2000000 complexity points are allowed per 1 hour.","extensions":{"type":"ratelimited","code":"RATELIMITED","statusCode":429,"userError":true,"meta":{"rateLimitResult":{"allowed":false,"requested":1422,"remaining":625,"duration":3600000,"limit":2000000}}}}]}"#;

/// A Linear answering every call with a 429 whose complexity bucket resets at
/// `reset`, and the number of calls it has seen.
async fn linear_spent_until(reset: DateTime<Utc>) -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let app = Router::new().fallback(any(move || {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(
                    "x-ratelimit-complexity-reset",
                    reset.timestamp_millis().to_string(),
                )],
                COMPLEXITY_SPENT,
            )
                .into_response()
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), calls)
}

fn api_at(base: &str) -> LinearAgentApi {
    LinearAgentApi::with_base_url(
        http_client(moatless_core::config::HttpConfig::default().linear),
        Arc::new(moatless_ports::identity::MockAppCredentials::new()),
        "test-org".to_string(),
        None,
        None,
        base,
    )
}

async fn call(api: &LinearAgentApi) -> AdapterError {
    api.graphql_with_token(
        "lin_test",
        serde_json::json!({ "query": "{ viewer { id } }" }),
    )
    .await
    .expect_err("Linear's budget is spent")
}

#[tokio::test]
async fn a_spent_budget_holds_the_credential_until_linears_reset() {
    let reset = Utc::now() + chrono::Duration::minutes(7);
    let (base, calls) = linear_spent_until(reset).await;
    let api = api_at(&base);

    for _ in 0..3 {
        let AdapterError::Shared(SharedAdapterError::RateLimited { retry_at, .. }) =
            call(&api).await
        else {
            panic!("a spent budget is a rate limit");
        };
        let retry_at = retry_at.expect("Linear named its reset");
        assert_eq!(retry_at.timestamp_millis(), reset.timestamp_millis());
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a held credential reached Linear"
    );

    let rebuilt = api_at(&base);
    assert!(matches!(
        call(&rebuilt).await,
        AdapterError::Shared(SharedAdapterError::RateLimited { .. })
    ));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a new client forgot the hold"
    );
}

/// Linear also refuses inside an HTTP 200 or 400; the hold then falls back to
/// its floor, since no reset header names a time.
#[tokio::test]
async fn a_refusal_without_a_reset_still_holds_for_the_floor() {
    let api = api_at(&stub_provider(StatusCode::BAD_REQUEST, RATE_LIMITED).await);
    let before = Utc::now();

    let AdapterError::Shared(SharedAdapterError::RateLimited { retry_at, .. }) = call(&api).await
    else {
        panic!("a RATELIMITED answer is a rate limit");
    };
    let held = retry_at.expect("the hold names when it ends") - before;
    assert!(held >= chrono::Duration::seconds(59), "{held}");
    assert!(held <= chrono::Duration::seconds(61), "{held}");
}
