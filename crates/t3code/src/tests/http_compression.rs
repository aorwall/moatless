//! The JSON read routes negotiate compression and revalidate by `ETag`; the
//! socket does neither.

use super::fixtures::*;
use super::*;
use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

async fn shell(accept_encoding: Option<&str>) -> Response {
    let mut builder = Request::builder().uri("/api/orchestration/shell");
    if let Some(encoding) = accept_encoding {
        builder = builder.header("accept-encoding", encoding);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request.extensions_mut().insert(viewer());
    router(state()).oneshot(request).await.unwrap()
}

/// A client that offers gzip gets it: the layer is wired to this route, which
/// is the ~5x saving on the thread bootstrap the client pulls over HTTP for
/// exactly this reason.
#[tokio::test]
async fn a_client_that_offers_gzip_gets_a_gzipped_body() {
    let response = shell(Some("gzip")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok()),
        Some("gzip")
    );
}

/// A client that offers nothing still gets a readable body: compression is
/// negotiated, never forced on a client that cannot decode it.
#[tokio::test]
async fn a_client_that_offers_no_encoding_gets_an_uncompressed_body() {
    let response = shell(None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
}

async fn shell_with(headers: &[(header::HeaderName, &str)]) -> Response {
    let mut builder = Request::builder().uri("/api/orchestration/shell");
    for (name, value) in headers {
        builder = builder.header(name, *value);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request.extensions_mut().insert(viewer());
    router(state()).oneshot(request).await.unwrap()
}

fn header_of<'a>(response: &'a Response, name: &header::HeaderName) -> Option<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// A browser lists zstd beside the others at equal weight, and zstd wins.
#[tokio::test]
async fn a_browser_offering_zstd_gets_zstd() {
    let response = shell(Some("gzip, deflate, br, zstd")).await;
    assert_eq!(
        header_of(&response, &header::CONTENT_ENCODING),
        Some("zstd")
    );
}

/// The tag is taken before encoding, so a client switching encodings still
/// revalidates against the same one.
#[tokio::test]
async fn a_read_is_tagged_alike_in_every_encoding_and_revalidated_each_use() {
    let plain = shell(None).await;
    let zstd = shell(Some("zstd")).await;
    let etag = header_of(&plain, &header::ETAG).unwrap().to_owned();
    assert!(etag.starts_with("W/\""), "{etag}");
    assert_eq!(header_of(&zstd, &header::ETAG), Some(etag.as_str()));
    assert_eq!(
        header_of(&plain, &header::CACHE_CONTROL),
        Some("private, no-cache")
    );
}

#[tokio::test]
async fn a_client_holding_the_current_body_gets_a_bodiless_304() {
    let etag = header_of(&shell(None).await, &header::ETAG)
        .unwrap()
        .to_owned();
    let response = shell_with(&[
        (header::IF_NONE_MATCH, etag.as_str()),
        (header::ACCEPT_ENCODING, "zstd"),
    ])
    .await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(header_of(&response, &header::ETAG), Some(etag.as_str()));
    assert!(header_of(&response, &header::CONTENT_ENCODING).is_none());
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert!(body.is_empty());
}

#[tokio::test]
async fn a_client_holding_another_body_gets_this_one() {
    let response = shell_with(&[(header::IF_NONE_MATCH, "W/\"0000\", \"1111\"")]).await;
    assert_eq!(response.status(), StatusCode::OK);
}
